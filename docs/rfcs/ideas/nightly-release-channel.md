---
stage: idea
---

# Nightly Release Channel & Feature Graduation

## Summary

Establish an automated `nightly` release channel alongside `stable` (`v0.2.0`), shipping nightly binaries with `features.toml`-registered experimental capabilities enabled and publishing `nightly.docs` so experimental features can be dogfooded and graduated cleanly without leaking into stable releases.

## Motivation

`features.toml` and `CompiledCapabilities` already split `locald` into `stable` and `nightly` build channels, and `locald-docs` builds both `LOCALD_DOCS_CHANNEL=stable` and `LOCALD_DOCS_CHANNEL=nightly`. However, `.github/workflows/release.yml` only cuts stable tag releases (`v*`), `install.sh` and `locald selfupgrade` only target the latest stable GitHub Release, and there is no automated nightly artifact or docs publishing pipeline.

Without an automated nightly channel immediately after `v0.2.0`, experimental work (such as the WASM plugins distillation/enhancement pass) has no frictionless dogfooding lane.

## Scope & Open Questions

1. **Tag & release naming:** Rolling `nightly` prerelease vs. dated `v0.2.0-nightly.YYYYMMDD` tags (and retention/pruning policy).
2. **Installer & selfupgrade UX:** `LOCALD_CHANNEL=nightly` in `install.sh` and `locald selfupgrade --channel nightly|stable`, keeping `stable` as the safe default and preserving macOS Developer ID signing + notarization continuity across channel switches.
3. **Docs publishing:** Publishing `nightly` Starlight docs alongside `stable` docs (plus embedding the matching channel's docs inside each binary).
4. **Feature graduation checklist:** Concrete criteria for promoting a feature's `channel` in `features.toml` from `nightly` to `stable`.
