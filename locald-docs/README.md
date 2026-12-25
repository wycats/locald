# locald-docs

The `locald` documentation site, built with Astro + Starlight.

This site is intended to be the public, persona-driven entry point for documentation.
Operational and architectural truth for contributors lives directly in `locald-docs/src/content/docs/internals/` (with design axioms synced from `docs/design/`).

## Develop

```bash
pnpm install
pnpm dev
```

Then open the dev server URL printed by Astro (typically `http://localhost:4321`).

## Build

```bash
pnpm build
```

The build output is written to `dist/`.

## Repository integration & hosted deployment

The same Astro Starlight codebase serves two targets:

1. **Embedded offline docs (`https://docs.locald.localhost`):** Embedded into `locald-server` at build time (`crates/locald-server/build.rs`), which pins `LOCALD_DOCS_SITE=https://docs.locald.localhost` and matches `LOCALD_DOCS_CHANNEL` to compiled Cargo features.
2. **Hosted docs (`https://locald.wycats.dev`):** Deployed automatically via the Vercel Git integration (`locald-docs` project, configured by root [`vercel.json`](../vercel.json)), publishing production from `main` and preview URLs on pull requests while skipping commits that do not touch docs inputs (`ignoreCommand`).

If you’re changing docs as part of a feature, verify both:

1. The site builds (`pnpm build`).
2. The repo docs checks pass (`cargo xtask check --docs`).
