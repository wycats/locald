---
stage: idea
---

# Root CA X.509 Name Constraints & Custom Domain TLS Policy

## Summary

Restrict `locald`'s machine-local Root CA with X.509 Name Constraints (RFC 5280 §4.2.1.10) so browsers and TLS clients only accept leaf certificates it signs for local development namespaces (`.localhost` / `localhost`, and any explicitly decided local-only suffixes), rather than trusting the local Root CA as an unconstrained root for the entire public internet.

## Motivation

`locald` already protects its Root CA at runtime by only minting leaf certificates on demand for hostnames currently owned in its live `DomainIndex` (`crates/locald-server/src/tls.rs`) and enforcing `0600` user-only permissions on `rootCA-key.pem`. However, the Root CA certificate generated in `crates/locald-utils/src/cert.rs` currently carries no `NameConstraints` extension.

During our December 2026 positioning and messaging recon (`docs/research/2026-12-positioning-and-messaging-dossier.md`), trusting a machine-local Root CA surfaced as one of the clearest security objections from developers evaluating local HTTPS tools. Adding X.509 Name Constraints is a defense-in-depth guarantee enforced by the browser itself: even if `rootCA-key.pem` were ever exfiltrated from a developer's laptop, browsers would refuse to trust a certificate signed by it for `github.com` or a bank domain.

The conceptual tension is that `locald-core/src/domain.rs` currently allows projects to configure custom non-`.localhost` domains in `locald.toml` (for example, `acme.test` for third-party OAuth providers that reject `.localhost` redirect URIs, or legacy `.local` setups). A Root CA strictly constrained to `localhost` / `.localhost` would cause browsers to reject leaf certificates for those custom domains.

## Rough Direction & Open Questions

1. **Permitted subtree scope:** Should the default Root CA permit only `localhost` + `.localhost`, or also RFC 6761 / IANA reserved local-use suffixes such as `.test` (and `.internal` / `.local`)?
2. **Custom domain escape hatch:** If a user configures a domain outside the permitted subtrees, should `locald` reject HTTPS for that domain, fall back to HTTP, or require an explicit opt-in unconstrained/extended CA profile?
3. **Cross-platform verifier behavior:** Verify exact evaluation of `critical = true` `NameConstraints` (`rcgen::NameConstraints` / `GeneralSubtree::DnsName`) on trust-anchor roots across macOS `Security.framework` (Safari / SecTrust), Chromium (Chrome Root Store / BoringSSL), Firefox (`mozilla::pkix`), `rustls-webpki`, and future Windows CryptoAPI — especially whether both `DNS:localhost` and `DNS:.localhost` are required for apex + subdomain matching.
4. **Migration for existing installs:** Existing `locald` users already have an unconstrained `locald Development CA` trusted in System Keychain / Linux trust stores. Decide whether Name Constraints apply only to newly generated Root CAs plus an explicit `locald admin rotate-ca` (or `admin setup --rotate-ca`) flow so upgrades do not surprise running machines.
