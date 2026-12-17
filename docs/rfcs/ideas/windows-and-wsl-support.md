---
stage: idea
---

# Windows & WSL2 Support

## Summary

Make `locald` work reliably for Windows developers by defining the Windows support architecture (evaluating native Windows vs. WSL2 with a thin Windows host helper for trusted TLS and ports `80`/`443`) and establishing Windows CI/release coverage.

## Motivation

Windows is a high-priority target for `locald`, yet `locald` currently has no Windows CI lane, no Windows release artifacts, and untested WSL2 behavior.

Earlier WSL sketches (`RFC 0131` and `RFC 0133`, retired) assumed an obsolete container-era host shim protocol and arbitrary per-port `netsh portproxy` rules. Today's `locald` architecture is much cleaner:

- Modern Chromium/Edge browsers on Windows resolve `*.localhost` natively without editing `C:\Windows\System32\drivers\etc\hosts` for `.localhost` domains.
- `locald` concentrates external traffic on front-door ports `80`/`443` and local root CA trust.
- macOS (`RFC 0157`) already demonstrates a thin, auditable platform helper pattern (`locald-helper`) paired with a single-binary `locald`.

If `locald` supports WSL2, the Windows host side only needs a thin helper for Windows Certificate Store trust and front-door `80`/`443` reachability (plus optional hosts sync for custom non-`.localhost` domains). Before committing to a design, we also need to weigh **native Windows execution** against **WSL2 + thin Windows helper** (or a phased combination of both).

## Scope & Open Questions

1. **Primary execution model:** Native Windows daemon + host services (PowerShell/cmd/Node/Postgres, Windows Job Objects for process-tree ownership, Windows Service/UAC helper) vs. Linux `locald` inside WSL2 paired with a thin Windows host helper — or both?
2. **Front-door networking & CA trust:** Exact mechanism for privileged ports `80`/`443` (Windows service / `HTTP.SYS` / loopback listener), Windows Root CA installation & clean teardown, and WSL2 mirrored vs. NAT networking.
3. **IPC & privilege boundary:** Transport and caller authentication across the boundary (named pipe / Windows service security descriptor for native Windows; `AF_VSOCK` or Windows-interop helper invocation for WSL2).
4. **Distribution & CI:** Native Windows binary packaging, code signing, `selfupgrade` on Windows (replacing a running `.exe`), and gating cross-platform behavior on `windows-latest` CI.
