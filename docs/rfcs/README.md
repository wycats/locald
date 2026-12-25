# `locald` RFCs

`locald` tracks durable architectural and user-facing decisions in staged RFCs following `/rfc-flow`.

- **Canon (everyday descriptive truth):** [`locald-docs/src/content/docs/`](../../locald-docs/src/content/docs/) (`reference/` and `internals/architecture/`)
- **Full stage-grouped listing:** [`INDEX.md`](INDEX.md) (generated via `cargo xtask rfcs index`, verified by `cargo xtask rfcs check`)
- **Template:** [`0000-template.md`](0000-template.md)
- **Stage 0 ideas:** [`ideas/`](ideas/) (unnumbered slugs; WIP cap: 8–10)
- **Numbered RFCs:** flat permanent paths `docs/rfcs/XXXX-slug.md`, with minimal YAML frontmatter (`stage:`, optional `superseded_by:`, optional `amended_by:`).

## Current Epic

**Platform Parity: Linux Lifecycle Parity & Minimal Stable Shim** *(following shipped [`v0.2.1`](https://github.com/wycats/locald/releases/tag/v0.2.1) and hosted docs at [`locald.wycats.dev`](https://locald.wycats.dev))*

- [`0158-linux-lifecycle-parity-and-minimal-stable-shim.md`](0158-linux-lifecycle-parity-and-minimal-stable-shim.md) (`proposal → accepted → available`): feature-minimal stable `locald-shim` (gating `libcontainer`/cgroups behind `experimental-containers`), native `linux_trust` replacing `ca_injector`, uniform `sudo`, transactional `admin setup` / `admin teardown` / `LinuxUpgradePlatform`, standard-mode `RFC 0155` `InstallationRecord` v1 activation, `RFC 0110` `Privileged::acquire` sealing, and privileged Linux CI E2E coverage.

## Next Epic

**Windows & WSL2 Support, followed by `guest-sandbox` Composition**

- [`ideas/windows-and-wsl-support.md`](ideas/windows-and-wsl-support.md): native Windows vs. WSL2 + thin Windows host helper for CA trust and ports `80`/`443`, plus `windows-latest` CI.
- [`ideas/guest-sandbox-composition.md`](ideas/guest-sandbox-composition.md): thin composition boundary with `guest-sandbox` over `locald-publisher-protocol` (`0155`) for isolated microVM/OCI workloads.
- *(Follow-on tracks: [`ideas/ca-name-constraints.md`](ideas/ca-name-constraints.md) for cross-platform Root CA X.509 Name Constraints & custom-domain TLS policy, `portless/sdk` interoperability alongside `RFC 0155`, [`ideas/nightly-release-channel.md`](ideas/nightly-release-channel.md) for automated nightly binaries + `nightly.docs`, and a WASM plugins distillation/cleanup/enhancement pass on Stage 3 RFCs `0038`/`0129`.)*

## Architecture Map

### Settled Core Contracts (`stage: recommended`)
- **Daemon, State & Configuration:** `0001`, `0002`, `0003`, `0004`, `0005`, `0006`, `0007`, `0008`, `0009`, `0012`, `0013`, `0017`, `0026`, `0028`, `0032`, `0033`, `0036`, `0037`, `0044`, `0050`, `0094`
- **Distribution, Packaging & Platforms:** `0025`, `0039`, `0078`, `0157`
- **Networking, Routing & TLS:** `0011`, `0023`, `0024`, `0093`
- **Privilege Separation & Diagnostics:** `0010`, `0045`, `0053`, `0091`, `0096`, `0097`, `0099`, `0109`, `0110`, `0111`, `0125`
- **Services & External Publishers:** `0019`, `0020`, `0027`, `0029`, `0069`, `0079`, `0089`, `0090`, `0138`, `0142`, `0155`
- **CLI, Dashboard, Docs & Testing:** `0014`, `0015`, `0016`, `0018`, `0031`, `0034`, `0040`, `0054`, `0058`, `0063`, `0066`, `0070`, `0071`, `0082`, `0083`, `0087`, `0100`, `0145`, `0149`
  *(Historical superseded Stage 4 records retained with `superseded_by:` pointers: `0073`→`0100`, `0075`/`0077`→`0098`, `0081`→`0087`.)*

### Nightly Quarantine (`stage: available`, `features.toml`)
- **WASM Plugins (`experimental-plugins`):** `0038`, `0129` — implemented behind `features.toml` nightly gating; scheduled for a distillation, cleanup, and enhancement pass after current work completes.

### Post-RFC Pass 2–4 Architecture (Living Canon)
- Present-tense contracts introduced after the early RFC sequence (daemon launch supervision, `Always On` & demand leases, managed `locald try`, worktree identity & `locald-vscode`, `locald ai`/`locald mcp`, everyday dashboard) are documented directly in [`locald-docs/src/content/docs/internals/architecture/`](../../locald-docs/src/content/docs/internals/architecture/) and [`reference/`](../../locald-docs/src/content/docs/reference/).
