---
title: "Architecture: State & Lifecycle"
description: Daemon launch supervision, control handoff, durable state stores, transactional publication journals, birth-verified process recovery, startup project isolation, and storage layout.
---

`locald` enforces two foundational lifecycle invariants across its daemon and project state:

1. **Existence ≠ Readiness:** A failed `Ping` or refused application socket never proves a daemon is absent and never authorizes launching a duplicate or signalling a PID from disk.
2. **Project Independence:** Once shared daemon infrastructure is verified, one unavailable checkout or ambiguous prior process must wait visibly in `Verifying` without blocking unrelated projects.

## 1. Storage Layout & Sandbox Isolation (`locald_core::storage`)

All durable daemon state lives under `locald_core::storage::data_dir()`, keeping user repositories free of `.locald/` artifacts:

| Mode | Data Directory (`data_dir()`) | Global Config (`config.toml`) |
| --- | --- | --- |
| **macOS (standard)** | `~/Library/Application Support/com.locald.locald` (`ProjectDirs::data_local_dir`) | `~/Library/Application Support/locald/config.toml` (`BaseDirs::config_dir`) |
| **Linux (standard)** | `$XDG_DATA_HOME/locald` (fallback `~/.local/share/locald`) | `$XDG_CONFIG_HOME/locald/config.toml` (fallback `~/.config/locald/config.toml`) |
| **Sandbox (`--sandbox <name>`)** | `~/.local/share/locald/sandboxes/<name>/data/locald` | `~/.local/share/locald/sandboxes/<name>/config/locald/config.toml` |

Inside `<data_dir>`:

```text
<data_dir>/
  daemon/
    owner.lock                 # Exclusive flock daemon lifetime lease (0600)
    control.sock               # Early authenticated lifecycle control socket (0600)
    launch-<id>.log            # Structured startup/timing & daemon log per launch (newest 20 retained)
  run/
    publisher-v1.sock          # External publisher UDS (0600 inside 0700 run/)
    publisher-v1.sock.owner    # Persistent flock + recorded SocketFileIdentity
  catalog.json                 # Durable project/worktree/domain catalog (schema v6)
  catalog.writer.lock          # Exclusive flock catalog mutation lock
  catalog-publication.json     # Replayable catalog + /etc/hosts journal (while in flight)
  lifecycle-transaction.json   # Replayable catalog + availability batch journal (while in flight)
  state.json                   # Minimal runtime ownership ledger (PIDs + OS birth identities)
  drafts/<sha256(path)>.json   # Unsaved `locald try` declarations
  instances/<instance_id>/
    availability.json          # Per-instance availability policy & DemandLeases (schema v1)
    postgres/<resource_id>/    # Managed Postgres data directories
  projects/<name>-<hash8>/.locald/  # Ephemeral project artifacts (crashes, builds)
```

### Sandbox Isolation Rules

`locald --sandbox <name>` sets `LOCALD_SANDBOX_ACTIVE=1`, `LOCALD_SANDBOX_NAME`, `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, and `LOCALD_SOCKET`.

- **Cross-platform XDG override:** When `LOCALD_SANDBOX_ACTIVE` is set, `data_dir()` and `config_dir()` honor `XDG_DATA_HOME`/`XDG_CONFIG_HOME` on **macOS as well as Linux**, completely bypassing `~/Library/Application Support`.
- **Fail-closed standard lookup:** `standard_data_dir()` returns `None` whenever `LOCALD_SANDBOX_ACTIVE` is set or only relative paths are available, preventing sandbox variables from redirecting standard installation probes.
- **Port-override fence:** `LOCALD_HTTP_PORT` and `LOCALD_HTTPS_PORT` are rejected outside sandbox mode (`boot::policy::validate_port_override_policy`). Standard mode always binds 80/443 via the platform helper; sandbox mode defaults to unprivileged 8080/8443.

## 2. Daemon Launch Supervision, Control Handoff & In-Place Restart

`locald-server` never self-daemonizes and never writes a PID file. Background launches go through `locald_utils::daemon::launch()` (`crates/locald-utils/src/daemon/launch/`):

1. **Exclusive lease reservation:** The launcher acquires a nonblocking `flock(LOCK_EX)` on `daemon/owner.lock` (`Lease::reserve`), also checking that no older daemon holds `catalog.writer.lock`. If either lock is busy, launch is suppressed immediately.
2. **Async-signal-safe launch supervisor:** The launcher forks a supervisor process that stays in the existing binary image without calling `exec`, calls `setsid()`, closes all unowned descriptors (`>= 9`), forks and `exec`s the `locald server start` candidate (inheriting the lease FD via `LOCALD_INTERNAL_DAEMON_LEASE_FD`), and serves `daemon/control.sock` immediately — even if the initiating CLI times out or exits.
3. **Atomic control handoff:** After constructing its Tokio runtime, the daemon validates the inherited lease FD by `(dev, ino)` + `flock`, binds a private `control.next` listener, verifies its `locald-control` worker thread is answering, atomically `rename()`s `control.next` over `control.sock`, and executes a 1-byte handoff protocol (`H` → `A` released / `S` stopped) over the supervisor pipe. Every `stop <instance>` targets the exact launch ID so retries can never stop a later daemon.
4. **Pre- vs. post-activation `Stop` boundary:** `Handle::begin_activation()` executes immediately before HTTP/HTTPS/publisher servers, IPC, and project restoration begin. A `Stop` accepted *before* activation prevents activation and exits promptly even if a native preflight worker is blocked. After activation, `Stop` shuts down publisher authority, managed services, and admitted ad-hoc containers; if any child exit remains unconfirmed, the daemon **retains both `owner.lock` and `catalog.writer.lock`**, marks control status `"shutdown needs attention; see retained logs"`, and waits for another explicit `locald server shutdown` retry rather than reporting false success.
5. **In-place `execve` restart:** On binary upgrade, after managed services stop, the daemon returns control **and** sends the `catalog.writer.lock` FD back to the supervisor via `SCM_RIGHTS` (`C` → `T`) before calling `execve` (`boot::catalog_lock::exec_restart`). The replacement image regains catalog access only after taking lifecycle control, preventing an older or stalled replacement from starting apps while the supervisor still holds raw child-reap authority. Launch identity and `daemon/launch-<id>.log` are preserved across `execve`, while structured `locald_startup` timing records distinguish images by invocation ID.

## 3. Durable Store Decomposition & Crash Safety

Every durable store uses `locald_core::storage::atomic`: fail-closed `symlink_metadata` checks (broken symlinks never read as absent), full ancestor directory `fsync` on first publish, sibling `.tmp` write + `sync_all` + atomic `rename`/`hard_link`, and an explicit `PublishedNotDurable` error if the post-rename parent `fsync` fails.

### `catalog.json` (Schema v6)

`ProjectCatalog` (`crates/locald-core/src/catalog.rs`) is mutated exclusively under `catalog.writer.lock` and stores:

- Hierarchical identity records: `repositories` (`RepositoryId`), `worktrees` (`WorktreeId`), `projects` (`ProjectId`), and physical checkouts `instances` (`ProjectInstanceId`) with `current_path`, `last_known_path`, and `CatalogPresence`.
- `domain_index` (`DomainIndex`) for exact and single-label wildcard claims.
- `agent_bindings`, `published_services` declarations, and `retired_configuration_revisions` (preventing forgotten Git checkouts from replaying old publisher revisions).
- Legacy `registry.json`, `attachments.json`, and `state.json` files are read-only bootstrap import evidence on initial catalog creation.

### `instances/<id>/availability.json` (Schema v1)

`AvailabilityStore` (`crates/locald-core/src/availability/`) persists daemon-owned availability intent per `ProjectInstanceId`:

- **`always_on` (Always On):** Keeps an unpaused project running across terminal/browser close and daemon restarts.
- **Renewable `DemandLease`s:** Independent wall-clock leases keyed by `DemandKey` (with private owner identities hashed via domain-separated SHA-256 into `OpaqueDemandOwner` before persistence):
  - `ManualCli` (`locald up`): **4 hours**
  - `StoppedPageResume` (explicit Resume): **4 hours**
  - `VsCodeWindow` (editor adapter): **2 minutes** (renewed every 30s)
  - `AgentConversation` (MCP / agent session): **45 minutes** (15m active + 30m review grace)
- **Explicit `Pause` barrier:** `pause_through_generation` records the `activity_generation` covered by a manual pause (`locald stop` or dashboard Pause). Desired availability is `!is_paused() && (always_on || has_effective_demand)`. Passive renewals, log viewing, HTTP visits, or `locald save` never advance `activity_generation` across a pause barrier; only explicit Resume / `locald up` / `locald try` does.
- **Cooldown & launch context:** After the last effective demand expires without Pause, `shutdown_cooldown_until` grants a **2-minute** (`SHUTDOWN_COOLDOWN`) preservation window for already-running services (never authorizing cold restore after restart). `trusted_launch_path` persists the CLI `PATH` captured on explicit start so background restarts resolve host toolchains consistently.

### `state.json` — Minimal Ownership Ledger

`StateManager` persists only `PersistedServiceState` ownership records (`service_key`, `name`, `path`, `pid`, `process_identity`, `container_id`, `status`) — never serialized `locald.toml` copies, ports, or health snapshots. `PersistedProcessIdentity` captures high-resolution OS birth metadata alongside `process_group_id`:

- **macOS:** `proc_pidinfo(PROC_PIDTBSDINFO)` creation timestamp (`start_seconds`, `start_microseconds`) and `pbi_pgid`.
- **Linux:** Kernel `boot_id` plus `/proc/<pid>/stat` process `start_ticks` and PGID.

### `drafts/<sha256(path)>.json` — Managed `locald try`

`DraftStore` (`crates/locald-server/src/drafts.rs`) stores one unsaved single-service web setup per canonical checkout, bound to the directory's `(device, inode)` so a replaced checkout cannot inherit a draft:

- **Same lifetime, different save state:** `locald try` sets `Always On` and uses the exact same supervision, HTTPS routing, Pause, and restart recovery as a saved `locald.toml`.
- **Terminal-outcome guard:** If a draft finishes or fails before ever reaching `Ready` (`established == false`), `terminal_outcome` (`Succeeded` / `Failed`) suppresses automatic crash-loop relaunch until explicit retry — and stays active across `locald save` until a run reaches `Ready`.
- **Crash-safe non-restarting Save:** `locald save` (and dashboard Save) compares the caller-reviewed TOML against the current draft, persists `save_pending = true`, writes `locald.toml` via `NamedTempFile::persist_noclobber` (refusing to overwrite an existing `locald.toml` or `Procfile`), syncs the directory, marks `saved = true`, and adopts the running controller in place without changing PID, port, URL, logs, or Pause/Always On policy. `locald discard` stops the service, removes the draft record and domain claim, and retires its in-memory logs without touching checkout files.

### Transactional Publication (`PublicationStore`)

`PublicationStore` serializes cross-store mutations through two replayable journals recovered at startup before listener activation:

- **`catalog-publication.json`**: `Prepared → HostsApplied → StateCommitted | Aborted` — binds exact before/after `ProjectCatalog` images to their projected `/etc/hosts` `HostSet`.
- **`lifecycle-transaction.json`**: `Prepared → CatalogPublished → AvailabilityPublished → Complete` — binds catalog mutations together with one or more `PreparedAvailabilityBatch` images at a single `effective_at` timestamp.

## 4. Startup Isolation & Birth-Verified Recovery

Daemon startup (`boot::recovery` and `boot::lifecycle`) strictly separates shared authority gates from project-local work:

### Shared Startup Gates (Block Activation)

1. Exclusive `daemon/owner.lock` and `catalog.writer.lock` ownership + installation preflight (helper & CA trust on standard macOS).
2. Replay and validation of `catalog-publication.json` and `lifecycle-transaction.json` journals, plus publisher availability hydration.
3. Shared generated-file write-probe recovery (`generated_files::recover_startup_write_probes`).
4. Global decoding and connected-component classification of `state.json` into `RecoveryGroup`s (union-find over shared PIDs, PGIDs, and container IDs) without inspecting checkouts or sending signals yet.
5. Front-door HTTP/HTTPS binding and validation of every durable `published` origin against the bound HTTPS listener.

### Project-Local `Verifying` Gate & Cleanup

At daemon startup, every catalogued instance begins in `ProjectLifecycleState::Verifying`, retaining its catalog identity and domain claims while receiving no proxy route (and still accepting `Pause`):

- **Subprocess checkout verification:** `ProjectVerification` verifies each locator in a read-only hidden subprocess (`locald __verify-project`, 5-second timeout, never creating Git identity markers) behind an 8-slot `checkout_inspection_slots` semaphore (with a 6-second wait budget and permits held until child reap). Foreground `locald up`/`locald try` config discovery uses a separate 8-slot `config_discovery_slots` semaphore so background startup checks cannot starve interactive commands.
- **Conservative presence rules:** Already-`Missing` entries confirmed `NotFound` clear `Verifying` cleanly without mutating the catalog; `Active` entries confirmed absent transition cleanly to `Missing`; replacement checkouts (or `NonGit` directories converted via `git init`) fail verification with `LocatorVerification::Mismatch` and cannot inherit an old identity or domain claim. Mismatched instances stay in `Verifying` without spamming background 30-second re-inspections and surface an actionable `locald registry forget <instance-id>` recovery hint. Path-addressed mutations (`unpin`, `remove`) refuse unregistered replacement checkouts; exact-ID `locald registry forget <instance-id>` performs birth-verified previous-process recovery (without touching files in the replacement checkout), retires availability (including **Always On**), releases domain claims, and preserves `<data_dir>/projects/` and `<data_dir>/instances/` data directories intact on disk. At startup, verified-missing non-Always-On entries are auto-forgotten on the same data-preserving boundary, and `locald registry clean` reconciles `NonGit` locators with `classify_project_locator` so converted non-Always-On checkouts can also be pruned cleanly.
- **Birth-verified kill & restart:** `locald` never adopts orphaned processes and never signals by bare PID. Before starting a replacement, a project cleans up its connected `RecoveryGroup`s by matching live OS birth identity + PGID against `PersistedProcessIdentity`. Ambiguous or unverifiable PIDs block every instance sharing that `RecoveryGroup` and remain preserved in `state.json` across unrelated projects' saves, while unaffected projects recover normally.

## 5. Project Lifecycle State Machine

Each project instance projects one of nine privacy-safe `ProjectLifecycleState` values (`crates/locald-core/src/availability/model.rs`):

| State | Meaning |
| --- | --- |
| `Verifying` | Startup identity/policy/previous-runtime check is pending or needs attention. |
| `Starting` | Desired up; services are preparing, starting, or awaiting readiness (5m foreground budget; 30s background retry budget). |
| `Ready` | Every required service satisfies its authoritative readiness contract. |
| `Degraded` | Partially running or recovering while desired up. |
| `Failed` | Readiness failed or timed out; automatic retries follow backoff (`30s`, `1m`, `2m`, `4m`, `5m`) unless suppressed by a never-ready draft terminal outcome. |
| `CoolingDown` | Last live demand expired; existing runtime preserved until the 2-minute `SHUTDOWN_COOLDOWN` elapses. |
| `Paused` | Explicit `Pause` barrier suppresses `Always On` and older demands until explicit Resume. |
| `Stopped` | No active demand and not `Always On`; managed processes are stopped. |
| `Missing` | Catalogued checkout locator is absent on disk; identity and data dirs remain preserved until restored or forgotten (`locald registry clean`). |

A background availability maintenance loop ticks every **30 seconds** (`AVAILABILITY_MAINTENANCE_INTERVAL`), expiring stale leases, finishing cooldowns, dispatching due retries, and converging desired vs. actual runtime state.
