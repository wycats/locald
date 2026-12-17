# `locald` Agent & Contributor Guide

`locald` treats the local machine as a first-class platform: a daemon-first development environment where "clone → `locald up`" feels coherent (stable `*.localhost` domains, trusted HTTPS, managed services, and built-in observability).

## Source-of-Truth Layout

- **Living Canon (`locald-docs/src/content/docs/`):** Authoritative present-tense Reference (`reference/`) and Subsystem Architecture (`internals/architecture/`). Always update canon when behavior changes.
- **Design Axioms (`docs/design/`):** Source files (`vision.md`, `personas.md`, `workflow-axioms.md`, `axioms.md`, `axioms/**`) synced into `locald-docs/` by `locald-docs/scripts/sync-manifesto.mjs`. Edit sources under `docs/design/`, not the synced copies.
- **RFCs (`docs/rfcs/`):** Durable architectural and product decisions managed under `/rfc-flow`:
  - Stage 0 ideas: unnumbered slugs in `docs/rfcs/ideas/<slug>.md` (WIP cap: 8–10).
  - Numbered RFCs: flat permanent paths `docs/rfcs/XXXX-slug.md` with minimal YAML frontmatter (`stage: proposal | accepted | available | recommended | withdrawn`, optional `superseded_by:`, optional `amended_by:`).
  - Orientation & index: authored `docs/rfcs/README.md` (`Current Epic`, `Next Epic`, Architecture Map) and generated `docs/rfcs/INDEX.md` (`cargo xtask rfcs index`, verified by `cargo xtask rfcs check`).
  - **Rule:** Every stage transition (`idea→proposal`, `proposal→accepted`, `accepted→available`, `available→recommended`), demotion, and withdrawal requires explicit user confirmation. Merged PRs and passing tests supply evidence for a gate, never an automatic transition. Stage 4 (`recommended`) bodies stay frozen; record refinements via `superseded_by:` / `amended_by:` and update living canon.
- **Tactical & Historical Records (`docs/per/`, `docs/research/`):** Trunk-friendly execution notes, recon/PER records, and historical investigations.

## Non-Negotiable Product & Workflow Guardrails

### 1. Privileges Are the Default, Never Silently Degrade
The standard path is `sudo locald admin setup` once, then everything works — stable `*.localhost` domains on ports 80/443, trusted HTTPS certificates, and verified platform companions (`locald-agent.app` + `locald-helper` on macOS; `locald-shim` on Linux).

Never add silent fallback from privileged to unprivileged high ports. If privileged setup is missing or broken, fail closed with an actionable remediation message. See [docs/design/axioms/environment/09-managed-networking.md](docs/design/axioms/environment/09-managed-networking.md) and [docs/rfcs/0010-privileged-ports.md](docs/rfcs/0010-privileged-ports.md).

### 2. Always Use `--sandbox=<name>` in Automation and Tests
The only alternative to privileged mode is explicit sandbox mode (`--sandbox=<name>`), which isolates config, data, state, and sockets under its own sandbox root and skips privileged port/cert requirements. Always use `--sandbox=<name>` in automated tests and exploratory daemon runs so you never perturb the user's live daemon.

### 3. Never Manage Daemon Processes With Fragile Shell Scripts
Never start the daemon with `locald server start &`, `sleep`, `PID=$!`, or `kill`/`pkill`:

- Use `locald --sandbox=<name> up --json` (auto-starts and waits for readiness).
- Use `locald --sandbox=<name> server shutdown` for clean teardown.
- Keep commands rooted in a stable working directory (`cd` explicitly or pass `--project` / explicit paths).

### 4. Local Shift-Left Validation (`cargo xtask check`)
Run the relevant validation lanes locally before pushing (`lefthook` runs `pre-commit` and path-scoped `pre-push` checks automatically):

- `cargo xtask check --rust --tripwire --pre-push` (or `cargo xtask check --rust`)
- `cargo xtask check --docs` (validates RFCs, `INDEX.md`, screenshots, sidebar, TOML blocks, CLI manifest invocations, and both stable + nightly Starlight builds)
- `cargo xtask check --dashboard`
- `cargo xtask check --vscode`
- `cargo xtask rfcs check` / `cargo xtask rfcs index`
- `cargo xtask wire-types --check`
