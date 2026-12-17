---
stage: idea
---

# Repository-Declared Toolchains and Explainable Runtime Resolution

## 1. Summary

A daemon-managed service must not accidentally choose its language runtime from whichever `PATH` happened to reach locald first. Repository declarations are authoritative. locald should resolve those declarations into an exact, instance-scoped runtime environment and retain an explainable **resolution receipt**.

The receipt is derived cache and diagnostic evidence, not configuration. The repository remains the source of truth. A valid receipt records every filesystem observation that could have changed the answer: every file read, every candidate-file miss, discovery ancestors, higher-priority misses, indirect imports, and symlink/path identity. Present files have content digests. A file change or deletion, or the appearance of any previously missing candidate, invalidates the receipt. Read failures are errors, never misses. Resolver, provider/plugin, version-manager, installed-inventory, and relevant environment inputs are also recorded and revalidated.

The first useful target is deliberately narrow: host-executed Node services and their package manager, with proto as the first investigated version-manager provider. This is not a universal runtime framework, a new installer, or a reason to absorb every version manager's policy into locald.

This Stage 0 RFC records the agreed direction and proposes its technical consequences, reports a bounded read-only proto investigation, and presents choices for pins/ranges, precedence, fallbacks, installation approval, refresh, running-service invalidation, and migration from stored `PATH`. Those choices are intentionally not settled at Stage 0.

## 2. Motivation

### 2.1 Trigger

The motivating failure was an `axiomatic-color` background launch that selected Node 22 even though the repository declared `engines.node >=24`. locald did what its current contract says: an authenticated caller supplied `PATH`, locald persisted it for the project instance, and a later daemon-owned launch reused that path. The inherited search order happened to find Node 22.

That behavior is mechanically consistent but not a dependable project policy:

- the caller's shell is accidental input;
- the selection is hidden after the initiating terminal disappears;
- another editor, agent, login shell, or worktree may supply a different path;
- the result cannot explain why Node 22 won over `package.json`;
- the persisted path can outlive the installation state that gave it meaning.

A useful supported workflow for colleagues must answer, before launch:

1. What did this repository declare?
2. Which declaration won, and under what precedence?
3. Which exact installed runtime and package manager will run?
4. Which files, absent files, symlinks, environment values, resolver versions, and installed inventory produced that answer?
5. What changed since the answer was cached?
6. If the answer cannot be honored, what action is required?

### 2.2 Alignment with locald's canon

This proposal follows the current vision and axioms:

- **Decentralized Configuration (In-Repo):** toolchain intent travels with the code and differs legitimately by branch/worktree.
- **The Source of Truth:** locald discovers repository artifacts; a daemon database must not shadow them.
- **Daemon-First Architecture:** the daemon, not a transient shell, must be able to reproduce and explain a launch.
- **Ephemeral Runtime, Persistent Context:** processes may restart, while the exact resolution used for each generation remains inspectable.
- **Precise Abstractions:** proto may provide mechanisms, but locald must not claim an abstraction is sufficient when it cannot satisfy locald's dependency-trace contract.
- **Cross-Platform Portability:** supported providers need explicit capability checks and actionable failures rather than shell-specific magic.

This RFC narrows older, broader “build environment” ambitions. It does not revive a universal CNB/devcontainer runtime. The product goal is dependable host workflows, initially for Node and a package manager.

## 3. Scenarios

### 3.1 `axiomatic-color`: Node range plus exact pnpm

Assume the primary worktree contains:

```json
{
  "name": "axiomatic-color",
  "engines": { "node": ">=24" },
  "packageManager": "pnpm@10.6.5"
}
```

and no higher-priority Node declaration under the eventual approved precedence.

A successful explanation should resemble:

```text
Node request: >=24
  selected from: /src/axiomatic-color/package.json#engines.node
  higher-priority candidates checked:
    missing /src/axiomatic-color/.nvmrc
    missing /src/axiomatic-color/.node-version
  provider: proto 0.55.4 + installed Node plugin identity
  selected installed version: 24.21.0 (illustrative)
  executable: provider-returned exact Node executable

pnpm request: 10.6.5
  selected from: /src/axiomatic-color/package.json#packageManager
  selected installed version: 10.6.5
  dependency: the exact resolved Node runtime above
```

The exact Node version is a resolution result, not new configuration. If 24.21.0 is removed, the receipt is invalid. Whether locald chooses another installed `>=24`, offers installation, or fails is an open policy decision.

If `.nvmrc` later appears and `.nvmrc` has higher priority under the chosen policy, its prior exact-path miss invalidates the receipt before the next launch. locald must not continue treating `package.json` as current merely because that file's digest is unchanged.

### 3.2 Two worktrees

The same Git repository has two physical worktrees:

```text
/src/axiomatic-color
/src/axiomatic-color.worktrees/palette
```

Both begin with `engines.node >=24` and `packageManager pnpm@10.6.5`. Each `ProjectInstanceId` gets its own receipt with its own exact paths and path identities. If `palette/package.json` changes to `engines.node >=25`, only the palette receipt becomes stale and resolves again. The primary worktree's receipt remains valid.

A cache keyed only by repository identity, branch name, package digest, or selected executable is incorrect. The physical project instance and resolution root are part of the key. Symlinked entry paths record both the lexical path used and the resolved identity; changing a symlink target invalidates the affected receipt rather than silently transferring it to another worktree.

### 3.3 Conflicting declarations

A repository might contain `.nvmrc` with `22` and `package.json` with `engines.node >=24`. Possible policies include “the higher-precedence source wins with a warning,” “conflict is an error,” or “exact pins override ranges.” This RFC does not pick one. It requires the explanation to show both the winning declaration and every consulted source necessary to diagnose the conflict.

### 3.4 No declaration

A repository may contain no supported Node declaration. A global proto pin, the daemon's inherited `PATH`, and an explicit “no managed toolchain” mode are possible fallbacks. None is silently blessed here. Whatever policy is selected later must identify the fallback as such; it must not persist accidental caller state as hidden project configuration.

## 4. Terminology

- **Tool declaration:** repository content expressing a tool constraint, such as `engines.node`, `packageManager`, `.nvmrc`, or `.prototools`.
- **Discovery root:** the instance-scoped service working directory from which ancestor discovery begins.
- **Discovery boundary:** the last ancestor eligible for repository declaration discovery.
- **Resolver:** logic that discovers declarations and converts them into normalized constraints.
- **Provider:** an integration that maps a normalized constraint to an installed tool and exact executable environment. proto is the first investigated provider.
- **Resolution:** the exact tool versions and executable paths selected for one project-instance/service context.
- **Resolution receipt:** persisted derived evidence explaining a resolution and all inputs needed to revalidate it.
- **Observation:** a filesystem operation and outcome: present content, symlink metadata, exact absence, or read error.
- **Miss:** a confirmed “not found” outcome for an exact candidate path. Permission errors, I/O errors, malformed files, and unsupported file types are not misses.
- **Resolution generation:** an immutable identifier connecting a launched process to the receipt that produced its environment.
- **Legacy launch path:** the currently persisted caller-supplied `PATH`.

## 5. Requirements and proposed refinements

Agreed with the user: repository declarations should govern toolchain selection rather than accidentally persisted caller PATH; the per-instance resolution record is derived state; every consulted file and exact file miss must be recorded, with content digests, so changes, disappearance, or appearance invalidate the cache. The detailed path-identity, provider, trust, and lifecycle rules below are proposed refinements for review, not separately approved decisions.

### 5.1 Repository authority and state boundaries

1. Repository declarations are authoritative toolchain intent.
2. The receipt is cache and diagnostic evidence only. It cannot override, repair, or replace a repository declaration.
3. Receipts are scoped to the physical `ProjectInstanceId`, and further to the discovery root/tool set when services resolve from different working directories.
4. The version manager owns installed binaries. locald does not copy them into its state or claim installation ownership.
5. Caller `PATH` may remain host launch context for unrelated commands, but it is not durable hidden project toolchain policy.

### 5.2 Complete dependency evidence

A cacheable resolution must include:

1. every exact file path consulted;
2. a cryptographic digest of the bytes of every present file consulted;
3. every exact candidate path observed missing, including higher-priority candidates;
4. every discovery ancestor and the boundary decision;
5. every indirect file imported or referenced by a consulted config;
6. lexical paths, symlink-chain observations, resolved targets, and stable platform file identity where available;
7. resolver/locald schema version;
8. provider executable path, version, and content identity;
9. plugin locator, declared version, and installed artifact digest when a plugin participates;
10. relevant environment inputs, including meaningful absence (for example, no `PROTO_NODE_VERSION`);
11. host inputs that affect selection, such as OS and architecture;
12. installed-inventory or lock/remote metadata actually used to choose an exact version, with content identities;
13. the normalized request, selected exact version, executable paths, and reason each source won or was skipped.

If an integration cannot expose or mediate all of its filesystem dependencies, locald cannot describe its output as a valid reusable receipt. An executable path alone is insufficient.

### 5.3 Revalidation

1. A content change or deletion of any present consulted file invalidates the receipt.
2. Appearance of a file at any recorded miss invalidates the receipt.
3. A changed symlink link value, chain, target identity, or resolution outcome invalidates the receipt.
4. A changed resolver/provider/plugin/version/environment/inventory input invalidates the receipt.
5. Revalidation replays observations; timestamps are optimization hints, never proof.
6. Watch events are hints to revalidate, not the source of truth.
7. Validation happens at least before a process launch or relaunch. Refresh cadence while a service is already running remains an open policy.

### 5.4 Errors and trust

1. A read error is not absence. `EACCES`, malformed content, symlink loops, unsupported types, partial reads, and transient I/O errors produce an explained error or an explicitly non-cacheable result.
2. Repo-controlled resolver plugins, hooks, imported code, and executable config are code execution. Merely opening a repository must not silently grant that authority.
3. Secret environment values must not be printed in diagnostics. A receipt may retain a protected comparison digest and a redacted classification rather than plaintext.
4. Untraced I/O by a resolver/plugin fails the complete-receipt contract; locald must not quietly cache it.

## 6. Proposed architecture

Everything in this section is a proposal for review unless restating an invariant.

### 6.1 Resolution pipeline

For each host-executed service that needs a supported toolchain:

1. **Establish scope.** Resolve `ProjectInstanceId`, service working directory, lexical discovery root, physical identity, and repository boundary.
2. **Discover with an evidence sink.** Every existence check, read, import, and symlink traversal goes through a tracing filesystem interface. Candidate order comes from a versioned resolver profile.
3. **Parse declarations.** Produce normalized constraints plus source spans (for example `package.json#engines.node`). Malformed higher-priority input is an error, not a reason to pretend the file was absent.
4. **Resolve as a set.** Node and pnpm are related: pnpm requires Node. Produce one coherent plan rather than two unrelated path lookups.
5. **Select installed artifacts.** Ask the provider only for already-installed candidates or exact executable metadata. Network and installation are excluded from the initial read-only path.
6. **Construct the launch environment.** Prefer exact provider-returned executable directories and an explicit ordered `PATH` segment. Preserve non-tool host path entries only under a separately defined baseline policy. Do not depend on ambient shims re-running contextual discovery invisibly.
7. **Persist atomically.** Write the receipt under the project-instance namespace only after validation succeeds.
8. **Launch with a generation.** Associate the child with the receipt ID/generation so status can distinguish “running with generation N” from “repository now resolves to generation N+1.”

A provider response is evidence only when locald can connect it to complete inputs. If proto cannot provide that contract, a bounded locald-owned Node declaration resolver may perform discovery while proto is used only for a supported, explicit, non-installing exact-binary lookup. That split must be proven safe before implementation.

### 6.2 Traced filesystem semantics

A suggested observation model is:

```text
PathObservation {
  requested_path: AbsoluteLexicalPath,
  operation: Lstat | ReadLink | StatFollow | ReadBytes,
  outcome:
    Present {
      kind,
      platform_file_id?,
      size,
      sha256?,          // required for consulted regular-file bytes
      symlink_target?   // exact link payload for ReadLink
    }
    | Missing { os_code }
    | Error { class, sanitized_detail },
  edge: DirectCandidate | Ancestor | SymlinkHop | ImportedBy(path) | Inventory | ProviderArtifact,
}
```

Proposed path rules:

- Generate candidates from the lexical service working directory inside the registered project instance.
- Record the lexical ancestor chain and the physical identity of every traversed directory.
- Follow symlinks only where the chosen source format/provider would follow them, recording each hop and target.
- Reject escape from the approved trust/discovery boundary unless the user explicitly approves that source.
- Treat `ENOENT`/platform-equivalent absence as a miss only for the exact observed path and chain. Other outcomes are errors.
- Hash the exact bytes parsed, not a reserialized document.

This permits precise invalidation without claiming that inode/file IDs are portable configuration.

### 6.3 Candidate source profiles

A versioned **resolver profile** should define supported files, fields, ancestor traversal, precedence, parsing, and conflict behavior. Receipts store its version.

One candidate Node/proto-compatible profile is:

- at each eligible ancestor, consider `.prototools` and then ecosystem files according to an approved detection strategy;
- Node ecosystem candidates: `.nvmrc`, `.node-version`, `package.json`;
- within `package.json`: `devEngines.runtime`, then `volta.node`, then `engines.node`;
- pnpm ecosystem candidate: `package.json`;
- within `package.json`: `devEngines.packageManager`, `packageManager`, `volta.pnpm`, then `engines.pnpm`.

This mirrors the inspected proto plugin family, but it is not accepted policy. In particular, `.prototools` versus ecosystem precedence, nearest-ancestor behavior, exact-pin versus range conflicts, and whether `engines.pnpm` should participate need explicit review.

### 6.4 Receipt schema sketch

The exact storage format is deferred. A shape such as the following makes the state boundary visible:

```json
{
  "schema": 1,
  "receipt_id": "sha256:...",
  "project_instance_id": "...",
  "service_scope": "web",
  "discovery": {
    "lexical_root": "/src/axiomatic-color",
    "physical_root_id": "platform-specific opaque identity",
    "boundary": "/src/axiomatic-color",
    "ancestors": ["/src/axiomatic-color"]
  },
  "resolver": {
    "profile": "node-proto-compatible/v1",
    "locald_version": "...",
    "provider": {
      "name": "proto",
      "executable": "/Users/example/.proto/bin/proto",
      "version": "0.55.4",
      "sha256": "..."
    },
    "plugins": [
      { "tool": "node", "locator": "...node_tool-v0.17.9...", "sha256": "..." },
      { "tool": "pnpm", "locator": "...node_depman_tool-v0.17.6...", "sha256": "..." }
    ],
    "environment": [
      { "name": "PROTO_NODE_VERSION", "state": "absent" },
      { "name": "PROTO_CONFIG_MODE", "state": "absent" }
    ]
  },
  "observations": [
    { "path": "/src/axiomatic-color/.nvmrc", "outcome": "missing" },
    { "path": "/src/axiomatic-color/.node-version", "outcome": "missing" },
    { "path": "/src/axiomatic-color/package.json", "outcome": "present", "sha256": "..." }
  ],
  "requests": {
    "node": { "constraint": ">=24", "source": ".../package.json#engines.node" },
    "pnpm": { "constraint": "10.6.5", "source": ".../package.json#packageManager" }
  },
  "selected": {
    "node": { "version": "24.21.0", "executable": "..." },
    "pnpm": { "version": "10.6.5", "executable": "..." }
  },
  "inventory_inputs": [
    { "path": ".../node/manifest.json", "sha256": "..." },
    { "path": ".../pnpm/manifest.json", "sha256": "..." }
  ],
  "created_at": "diagnostic only; not validity proof"
}
```

The receipt ID should be derived from canonicalized evidence and result data, excluding display-only timestamps. Sensitive values are redacted or represented by protected comparison digests.

### 6.5 Persistence and status

Store the latest successful receipt and bounded prior-generation summaries under the existing project-instance data namespace, separate from workspace config and identity catalog. A receipt can be:

- `valid` — all evidence revalidates;
- `stale` — one or more inputs changed and re-resolution is pending;
- `blocked` — declarations are understood but no approved installed resolution exists;
- `error` — discovery or reading failed and no launch is safe.

Human and machine status should explain the selected source, exact versions, provider, stale reason, and remediation without exposing private paths more broadly than existing local authenticated surfaces allow.

### 6.6 Running services and invalidation

A changed declaration must never be silently hidden by a still-valid process handle. Suggested status:

```text
web: running with toolchain generation 7
repository toolchain receipt: stale (/.nvmrc appeared)
next action: policy pending / restart required
```

Whether locald immediately restarts, waits for normal convergence, prompts, or keeps the old process until explicit restart is deliberately unresolved. Any chosen behavior must preserve the old generation's receipt for attribution and must not relabel a running Node 22 process as Node 24.

## 7. Bounded proto integration investigation

### 7.1 Installed environment inspected

Read-only inspection found:

- proto executable: `/Users/wycats/.proto/bin/proto`;
- proto CLI version: `0.55.4`;
- configured installed Node plugin locator: `node_tool-v0.17.9`;
- installed Node WASM SHA-256: `76f0ed8e815a283aa0ae4f3694c10425c084e25d12944fe35c3430a5b4119132`;
- configured installed pnpm plugin locator: `node_depman_tool-v0.17.6`;
- installed pnpm WASM SHA-256: `41c8ca4d04f45baac0e65f9dfa33f28aa2e240e238568dc791bb83e16bf9c9e9`.

The installed plugin must not be conflated with current upstream `master`. Exact release source for Node 0.17.9 advertises `.nvmrc`, `.node-version`, and `package.json`; its `package.json` field order is `devEngines.runtime`, `volta.node`, then `engines.node`. Exact release source for node-depman 0.17.6 advertises `package.json`; for pnpm its field order is `devEngines.packageManager`, `packageManager`, `volta.pnpm`, then `engines.pnpm`. Current upstream has evolved and currently declares a higher minimum proto version, so upstream source is prior art, not proof of installed behavior by itself.

### 7.2 Supported CLI surfaces observed

- `proto debug config --json` returns merged config and a list of `.prototools` paths, including existing and missing ancestors.
- In this worktree it reported:
  - existing `/Users/wycats/.proto/.prototools`;
  - missing `/Users/wycats/.prototools`;
  - missing `/Users/wycats/Code/.prototools`;
  - missing `/Users/wycats/Code/locald.worktrees/.prototools`;
  - existing `/Users/wycats/Code/locald.worktrees/toolchain-resolution-rfc/.prototools`.
- `proto status --json` reports selected config source, requested version, resolved version, installed state, and product directory.
- `proto bin` documents returning an executable path (or related directory/shim path).
- `proto plugin info/list --json` exposes plugin locators, metadata, and installed inventories.
- `--log trace` exposes useful implementation diagnostics, but trace logs are not a stable dependency-manifest API.

### 7.3 Why wrapping proto is not yet sufficient

No inspected supported API/CLI returned the complete positive-and-negative dependency set required by this RFC.

Specifically:

- `debug config` traces `.prototools` ancestry but not all ecosystem candidates, content digests, imported files, symlink chains, or read-error classification.
- `status` returns the selected source/result but not every higher-priority miss or every file considered by the plugin.
- `bin` returns a path, which says what executable was chosen but not why the choice remains valid.
- trace logs showed reads and plugin calls, but upstream detection code uses `exists()` and silently continues on missing ecosystem files; misses are not emitted as a complete machine contract.
- plugin execution and version resolution can depend on plugin artifacts, config, installed manifests, cached remote-version data, OS/architecture, and environment. The inspected outputs do not package all of these as a revalidation receipt.
- proto config can select plugins, and plugins expose host capabilities such as command execution and network requests. Treating arbitrary repo-selected plugins as passive parsing would be a trust-boundary mistake.

Conclusion: proto is promising as the installed-binary owner and as prior art for Node semantics, but “call `proto bin` and cache the path” does not satisfy the agreed trace requirement.

### 7.4 Integration options

1. **Upstream trace contract (best semantic reuse, external dependency).** Work with proto on a supported resolve/explain API that returns complete observations, including misses, digests, imports, plugin identity, inventory/cache inputs, relevant environment, and errors. locald validates and persists that receipt.
2. **locald-owned bounded discovery plus proto exact lookup (smallest shippable candidate).** locald traces a fixed Node/pnpm source profile itself, resolves declarations under locald's reviewed policy, then uses a supported non-installing proto operation only to locate an exact already-installed version. This avoids pretending proto supplied the declaration trace, but risks semantic drift and still requires proof that exact lookup has bounded inputs and cannot auto-install.
3. **Mediated proto execution (high complexity).** Run proto/plugin filesystem and network access through a complete broker/sandbox that records every observation. This is cross-platform work and is disproportionate to the initial product goal.
4. **No cache for opaque provider results (safe but weak).** Re-run resolution before every launch and label it opaque. This still fails the product requirement for complete explanation and cannot be the supported endpoint.

Stage 0 recommends investigating option 2 as the smallest first slice while pursuing option 1 if proto is willing to expose a stable contract. It rejects the claim that an uninstrumented wrapper is sufficient.

## 8. Proposed small first slice

After the open policy choices are approved, a first implementation could be bounded to:

- host `exec` and `worker` services only;
- Node and pnpm only;
- one reviewed, versioned declaration profile;
- project-instance/service-working-directory receipts;
- locald-owned traced reads of `.prototools`, `.nvmrc`, `.node-version`, and `package.json` as selected by that profile;
- exact positive and negative path evidence with SHA-256 for every consulted present file;
- installed tools only;
- no network, install, update, `proto run`, `proto exec`, `proto shell`, `proto setup`, or auto-install;
- an explicit failure when provider lookup is not demonstrably read-only or when a matching installed tool is absent;
- status/explanation output and generation attribution;
- no custom repository plugin execution in the first slice.

This slice is useful if it makes `engines.node >=24` plus `packageManager pnpm@10.6.5` dependable for colleagues already using proto. It should not add generic plugin foundations or agent-specific behavior.

## 9. Decisions required before Stage 1

| Topic | Options to review | Why it is not settled here |
| --- | --- | --- |
| Pins and ranges | exact only; semver ranges over installed versions; ranges may offer approved install | `>=24` is essential prior art, but “highest installed,” “latest supported,” and lock semantics differ |
| Source precedence | proto `first-available`; prefer `.prototools`; prefer ecosystem; conflict error | Conflicting repo declarations need an intentional product rule |
| Package fields | adopt installed proto field order; use only `engines`/`packageManager`; conflict diagnostics | Compatibility and predictability trade off |
| Ancestor boundary | project root; Git worktree root; home (proto behavior); explicit monorepo root | Cross-worktree isolation and monorepo inheritance differ |
| Global/implicit fallback | fail; explicit caller opt-in; global proto pin; legacy `PATH`; system runtime | Repo authority must not become accidental global policy |
| Installation | never; explicit one-shot approval; per-project approval; provider config such as `auto-install` | Repo config can request downloads but should not silently authorize them |
| Refresh | before launch only; file-watch plus launch; periodic inventory revalidation | Correctness, responsiveness, and daemon overhead differ |
| Running service on invalidation | mark stale; graceful restart; approval-gated restart; fail next convergence | Avoid both surprise restarts and mislabeled runtime state |
| `.env`/service `PATH` | toolchain prefix wins; explicit service `PATH` wins; conflict error | Both are repo-authored, but one can defeat the toolchain declaration |
| Custom proto plugins/hooks | unsupported; trust prompt; allowlisted digest; sandboxed execution | Repository config can execute code or request network access |
| Remote version metadata | disallow initially; content-address and retain response; provider-owned freshness | Ranges can otherwise change without a repository edit |
| Missing package manager | fail; infer npm bundled with Node; infer lockfile manager | Useful convenience can become hidden policy |

## 10. Migration from stored `PATH`

The existing `trusted_launch_path` is valuable evidence of host launch context but must not be reinterpreted as repository toolchain configuration.

Migration options:

1. **Resolve-first cutover:** on first convergence after the feature ships, resolve repository declarations. If successful, launch with the receipt-derived toolchain and retain legacy path only as the non-tool baseline. If resolution fails, block with guidance.
2. **Warned compatibility window:** use legacy path only when no supported declaration exists, label the service `legacy-path fallback`, and require an explicit migration deadline or user action.
3. **Explicit opt-in:** leave existing projects unchanged until the user enables repository toolchain resolution, then never fall back silently.

Whichever option is chosen:

- no migration writes `.prototools`, `package.json`, `.nvmrc`, or other repository config;
- no receipt is synthesized from the old path;
- a currently running process keeps its truthful old generation label;
- two worktrees migrate independently;
- rollback must not erase repository declarations or provider installations.

## 11. Trust boundaries

Toolchain discovery crosses more trust boundaries than ordinary data parsing:

- `package.json`, `.nvmrc`, and plain `.prototools` values can be parsed as data.
- `.prototools` may also choose plugin locations and settings.
- resolver plugins are executable WASM and may receive host functions for command execution or network requests.
- package-manager installation can execute lifecycle scripts or downloaded binaries.
- indirect config imports can leave the repository boundary.
- provider metadata and global configuration are user-controlled external state.

The first slice should therefore parse only an approved data subset and perform read-only installed-binary lookup. Any future executable plugin/hook path needs explicit trust UX, origin/digest display, capability limits, complete I/O tracing, and revocation. “The repository declared it” establishes project intent; it does not by itself authorize arbitrary code execution during discovery.

## 12. Scope and non-goals

### In scope

- explainable repository declaration discovery;
- exact Node and pnpm runtime selection for host services;
- proto-first installed-binary integration investigation;
- per-project-instance receipts and invalidation;
- migration design from stored caller `PATH`;
- human- and machine-readable diagnostics.

### Not in scope

- a universal language runtime framework;
- changing proto, plugins, locald plugin foundations, or agent architecture in this RFC;
- installing, updating, or removing runtimes;
- editing repository toolchain declarations;
- container image runtime selection;
- replacing package lockfiles;
- guaranteeing production/build-platform parity;
- choosing all precedence/fallback/install/restart policies at Stage 0;
- live rollout or daemon-state mutation.

## 13. Acceptance cases for a future implementation

1. **Range honored:** with `engines.node >=24`, installed Node 22 and 24, and the approved range policy, a launch uses a matching Node 24+ or fails explicitly; it never silently uses 22.
2. **Package manager honored:** `packageManager: pnpm@10.6.5` launches pnpm 10.6.5 with the compatible resolved Node environment.
3. **Higher-priority appearance:** a recorded missing `.nvmrc` appears; the receipt invalidates even though `package.json` is unchanged.
4. **Present-file change:** `package.json` bytes change while preserving mtime; digest revalidation invalidates.
5. **Deletion:** the selected declaration file is deleted; the receipt invalidates and discovery restarts.
6. **Read error:** `.nvmrc` exists but is unreadable; locald reports a read error and does not treat it as absent.
7. **Malformed higher priority:** malformed `.nvmrc` does not fall through silently to `package.json`.
8. **Indirect import:** an imported config changes or disappears; the importing receipt invalidates.
9. **Symlink retarget:** a declaration symlink points to a new target with identical bytes; path identity evidence invalidates.
10. **Miss through symlink chain:** a previously missing target component appears; the receipt invalidates.
11. **Plugin change:** the provider locator is unchanged but installed WASM bytes change; the receipt invalidates and reports provider drift.
12. **Resolver upgrade:** locald's resolver profile version changes; old receipts do not remain silently valid.
13. **Environment override:** `PROTO_NODE_VERSION` appears, disappears, or changes; behavior follows the approved environment policy and invalidates prior evidence.
14. **Inventory drift:** the selected Node installation disappears; launch blocks or follows the approved refresh policy with a new receipt.
15. **Two worktrees:** changing a candidate file in the palette worktree does not invalidate the primary worktree receipt.
16. **Caller mismatch:** CLI `PATH` finds Node 22 while the repo resolves to Node 24; Node 24 wins and the explanation calls out repository authority.
17. **Daemon restart:** the persisted receipt is revalidated, not trusted solely because it was durable.
18. **Running generation:** after declaration drift, status truthfully identifies the exact receipt used by the still-running process.
19. **No installation surprise:** resolution with no matching installed runtime performs no download or install without the eventually approved authorization flow.
20. **No opaque success:** a provider that returns an executable without complete evidence cannot produce a valid cached receipt.

## 14. Drawbacks

- Complete negative evidence is more work than ordinary “find the first file” discovery.
- Range resolution introduces inventory and possibly remote-metadata inputs that exact pins avoid.
- Mirroring a bounded subset of proto semantics risks drift.
- Waiting for an upstream trace contract delays integration.
- Strict errors for unreadable or malformed higher-priority files may feel less forgiving than existing version managers.
- Instance-scoped receipt history consumes storage and adds status concepts.
- Trust-safe plugin handling limits advanced proto configurations in the initial slice.

These costs buy determinism and supportability. A background daemon amplifies hidden ambient state; explainability is not optional once locald promises to keep projects running.

## 15. Alternatives

### Keep persisted caller `PATH`

This preserves current behavior and shell flexibility, but leaves project policy accidental, hidden, and non-reproducible. It does not address the motivating failure.

### Require exact versions in `locald.toml`

This is simple but violates discovery-first repository authority when standard ecosystem declarations already exist, duplicates config, and weakens Vercel/Heroku-style range workflows.

### Always invoke version-manager shims

Shims provide convenient contextual selection, but their discovery occurs outside locald's explainability boundary. A selected path or successful launch does not establish complete dependencies.

### Containerize every service

An image can make runtime selection explicit, but it is disproportionate to the supported host workflow and contradicts the narrow goal of making existing Node repositories dependable.

### Resolve on every process spawn with no receipt

This reduces stale-cache risk but still cannot explain prior launches or attribute a running generation. It also does not satisfy complete trace requirements if the resolver remains opaque.

## 16. Prior art

- proto version detection: <https://moonrepo.dev/docs/proto/detection>
- current upstream Node plugin source: <https://raw.githubusercontent.com/moonrepo/plugins/master/tools/node/src/proto.rs>
- Vercel Node.js versions and `engines.node`: <https://vercel.com/docs/functions/runtimes/node-js/node-js-versions>
- Heroku Node.js support and `engines.node`: <https://devcenter.heroku.com/articles/nodejs-support>
- Netlify build software and `.nvmrc`/`.node-version`: <https://docs.netlify.com/build/configure-builds/available-software-at-build-time/>
- Volta project toolchains in `package.json`: <https://docs.volta.sh/guide/understanding>
- mise configuration hierarchy: <https://mise.jdx.dev/configuration.html>

Relevant locald context includes the canonical vision and source-of-truth/daemon/ephemeral-context/precise-abstraction axioms, RFC 0147's worktree-local configuration principle, RFC 0155's strict distinction between declarations and runtime fulfillment, and RFC 0116's emphasis on bounded supported workflows.

## 17. Evidence appendix

### 17.1 Current locald behavior

At repository commit `e9ff6a63e2e7483e47e49193ab452d87a2ba041f`:

- `crates/locald-cli/src/utils.rs` reads the caller's complete UTF-8 `PATH` as trusted launch context.
- `crates/locald-cli/src/handlers.rs` includes it in explicit manual `EnsureProject` requests.
- `crates/locald-server/src/ipc.rs` accepts it only for kernel-authenticated explicit Manual CLI ensure requests.
- `crates/locald-core/src/availability.rs` persists one optional `trusted_launch_path` in `ProjectAvailability`; explicit CLI activity replaces it, while agent context only seeds a missing value.
- `crates/locald-server/src/manager.rs` inserts that path for host-launched services, then permits `.env` and service environment values to override it. Host launch fails with `missing_launch_context` if no effective `PATH` exists.
- Process spawning sets effective environment entries but does not perform repository toolchain resolution.

This supports the claim that locald persisted inherited `PATH` correctly under its current design while still selecting the wrong project runtime.

### 17.2 Proto evidence

Read-only commands used included:

```text
proto --version
proto --help
proto debug config --help
proto --json debug config
proto status --help
proto --json status
proto bin --help
proto plugin info --help
proto plugin list --help
proto --json plugin list node pnpm
PROTO_NODE_VERSION=24.21.0 proto --json plugin info node
proto --log trace --json status
```

No `proto run`, `exec`, `install`, `setup`, `pin`, `upgrade`, or auto-install command was used.

Public source inspected included proto's `Detector`, `Resolver`, `VersionResolver`, `ProtoFileManager`, debug-config command, current Node/node-depman plugin source, and exact release source for installed plugin versions. The proto docs describe precedence as explicit CLI version, `PROTO_*_VERSION`, ancestor `.prototools`/ecosystem discovery, global pin, then failure. Source confirms ancestor config entries include empty entries to support traversal, while ecosystem candidate misses are checked with `exists()` and skipped without a receipt.

The installed worktree itself demonstrates why versions must be distinguished:

- repository `.prototools`: `node = "latest"`, `pnpm = "10.25.0"`;
- repository `.nvmrc`: `25`;
- global proto config: exact Node/pnpm pins;
- installed proto status selected repository `.prototools`, resolved `node = latest` to an uninstalled Node 26.9.0, and selected installed pnpm 10.25.0.

Those observations are investigation evidence only; no toolchain config was changed.


## 18. Residual uncertainty

- The installed WASM artifact behavior was correlated with its configured locator and exact release source, but the WASM was not decompiled or independently reproducibly built.
- The proto CLI may have supported surfaces not revealed by the inspected help/source. None found supplied the complete trace contract.
- Exact cross-platform semantics for symlink identity, case folding, Windows junctions, and file IDs need a Stage 1 portability design.
- Range resolution against only installed versions versus remote availability remains a product decision.
- The correct ancestor boundary for monorepos and nested package workspaces remains unresolved.
- Provider lookup must be proven incapable of auto-install/network mutation before it can enter the first slice.
- Vercel, Heroku, and Netlify behavior changes over time; their links are prior art, not delegated policy.

## 19. Unresolved questions

1. Which declaration precedence and conflict policy best matches the supported colleague workflow?
2. Is `>=24` resolved to highest installed matching, a platform-supported line, a lock-record value, or another deterministic rule?
3. Should the first slice accept only proto-managed installations, or can an explicitly identified system installation participate?
4. What is the repository discovery boundary for nested services and monorepos?
5. Can a supported proto exact-binary lookup be made strictly read-only with complete bounded inputs, or is an upstream API required first?
6. What user action authorizes installation, and is approval per version, project instance, repository, or provider?
7. When a running service's receipt becomes stale, what is the default restart behavior?
8. How should explicit service `PATH` configuration compose with toolchain declarations?
9. Which status details are safe for dashboard/agent projection versus authenticated local diagnostics?
10. What compatibility window, if any, should legacy stored `PATH` receive?
