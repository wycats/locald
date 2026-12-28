---
title: "Architecture: Networking"
description: How locald allocates ports, owns domains, proxies HTTP/2, HTTP/1.1, and WebSocket traffic, publishes /etc/hosts, and terminates TLS.
---

`locald` exposes local services on clean `.localhost` HTTPS origins without requiring per-project ports or external proxy binaries. The networking stack spans `crates/locald-core/src/domain.rs`, `crates/locald-hosts/`, `crates/locald-utils/src/{cert,macos_trust,notify}.rs`, and `crates/locald-server/src/{boot,host_capabilities,port_allocator,proxy,tls}*`.

## 1. Front-Door Listeners and Port Policy

The daemon binds its HTTP and HTTPS front-door listeners during startup (`boot/listeners.rs`) under policy enforced by `boot/policy.rs`:

- **Standard mode**: Always binds privileged ports `80` (HTTP) and `443` (HTTPS) through `host_capabilities::bind_privileged_port`:
  - **macOS**: `locald-helper` (`com.locald.helper` XPC `LaunchDaemon`) binds `127.0.0.1:80` and `127.0.0.1:443` and transfers the listening file descriptors over XPC.
  - **Linux**: setuid-root `locald-shim bind <port> <socket_path>` binds `0.0.0.0:80` and `0.0.0.0:443` and passes the descriptors over a temporary Unix socket via `SCM_RIGHTS`.
  - `LOCALD_HTTP_PORT` and `LOCALD_HTTPS_PORT` are rejected outside explicit sandbox mode so standard installations always serve clean portless origins.
- **Sandbox mode**: Binds unprivileged ports without invoking privileged helpers—defaulting to `8080` (falling back to `8081`) for HTTP and `8443` for HTTPS, or explicit `LOCALD_HTTP_PORT` / `LOCALD_HTTPS_PORT` overrides. HTTPS is advertised only when `CertManager` initializes successfully.

## 2. Upstream Port Allocation

Managed services that require an endpoint receive a port from `PortAllocator` (`port_allocator.rs`):

- Each allocation returns an RAII `PortGuard` that holds the port in a mutex-protected `pending` set and binds **both** `127.0.0.1:<port>` and `[::1]:<port>` (allowing IPv4-only reservation only when the host lacks IPv6 support: `EAFNOSUPPORT`, `EPROTONOSUPPORT`, or `EADDRNOTAVAIL`). An occupied IPv6 port rejects the candidate instead of creating a split-stack conflict.
- The guard releases its listening sockets (`release_listener()`) immediately before spawning the service while keeping the port marked `pending` until readiness confirms the bind, eliminating parallel-start port races.
- The assigned port is injected as `$PORT`. `locald` does not adopt arbitrary ports by scanning `/proc/net/tcp`; instead, a cross-platform port-mismatch monitor surfaces warnings when a process binds a different port than assigned (see [Architecture: Health Checks](/internals/architecture/health/)).

## 3. Domain Ownership (`DomainIndex`)

`DomainIndex` (`crates/locald-core/src/domain.rs`), published through an immutable `SharedDomainIndex` snapshot, is the single authority for hostname ownership:

- **Default naming**: Projects default to `<name>.localhost`; Git worktrees receive persistent `<slug>.on.<project-domain>` identities.
- **Patterns and precedence**: Claims are either exact hostnames or single-label wildcards (`*.suffix`, matching exactly one leading label). Exact claims always win over wildcards; among matching wildcards, the longest suffix wins.
- **Platform fallbacks**: `locald.localhost`, `localhost`, `docs.locald.localhost` (canonical embedded docs), `docs.localhost` (unclaimed fallback), and debug/opt-in dev UI hosts (`dev.locald.localhost`, `dev.docs.locald.localhost`, `dev.docs.localhost`) are built-in platform targets. Project services override platform fallbacks so `locald` can develop its own dashboard and docs through the normal workflow. Historical `.local` platform entries (`locald.local`, `dev.locald.local`, `docs.local`, `dev.docs.local`) are stripped on catalog load, and missing built-in platform fallbacks are backfilled before catalog validation.

## 4. Reverse Proxy (`ProxyManager`)

`ProxyManager` (`crates/locald-server/src/proxy/mod.rs`) is built on `axum`, `axum-server`, and `hyper`:

- **HTTPS negotiation**. The TLS listener advertises `h2` first and `http/1.1` second through ALPN. HTTP/2 clients can keep several streaming responses open and make new requests on the same TLS connection. WebSockets use the HTTP/1.1 `Upgrade: websocket` handshake and a bidirectional tunnel.
- **Authority routing**. The proxy resolves the normalized hostname from HTTP/2 `:authority` or HTTP/1.1 `Host` through `ServiceResolver` (backed by `DomainIndex`). If both are present, their hostnames and effective ports must agree. Managed and dev-UI upstreams receive HTTP/1.1 requests with the original authority, including any explicit port, in `Host`, and split HTTP/2 `Cookie` header lines are coalesced with `"; "` (RFC 9113 §8.2.3). On the return path, the proxy removes connection-specific fields, including fields named by `Connection`, before sending HTTP/2 response headers.
- **Control paths**: The only path-sensitive routes handled directly by the proxy are `/api` on dashboard hosts (`locald.localhost`, `localhost`, and enabled `dev.locald.localhost`) and `POST /api/projects/resume-domain` on paused or unavailable project domains.
- **Published-service ingress (`proxy/published.rs`)**: Non-primary aliases and plaintext HTTP requests to `type = "published"` services receive a `308 Permanent Redirect` to the canonical HTTPS primary semantic origin (preserving path and query). Forwarded requests strip caller-supplied `Forwarded`, `X-Forwarded-*`, and `X-Real-IP` headers, rewrite `Host` and forwarding headers to the canonical origin, disable idle connection pooling (`pool_max_idle_per_host(0)`), and bind streaming responses and WebSocket bridges to the lease's cancellation watch channel.

### Interstitials and Loading State

HTML status, error, unavailable, and loading pages are rendered by `proxy/pages.rs` with strict HTML escaping and zero external CDN dependencies (offline-safe):

- **500 ms loading race**: For managed-service `GET` requests accepting `text/html`, the proxy races the upstream request against a 500 ms timer unless the request sets `X-Locald-Passthrough` or the `(port, runtime_generation)` backend is in the 60-second `ResponsiveBackends` cache.
- **503 loading interstitial**: If the 500 ms timer wins (or the service is in `Building` state), `locald` returns `503 Service Unavailable` with `cache-control: no-store`, `retry-after: 1`, and `x-locald-interstitial: loading`. An inline script polls the current URL every second with `X-Locald-Passthrough: true` and `redirect: 'manual'`, reloading once the backend responds or redirects, and links directly to `https://locald.localhost` for live logs rather than embedding a log stream.
- **Unavailable and paused surfaces**: Paused or stopped projects render a `503` interstitial (`x-locald-interstitial: unavailable`) with a same-origin **Resume project** button backed by `POST /api/projects/resume-domain`. Published services render state-specific `503` explanations (`waiting_for_publisher`, `checking_endpoint`, `endpoint_unhealthy`, `route_paused`, `instance_missing`).

## 5. Hosts-File Publication (`locald-hosts`)

Auto-syncing `/etc/hosts` is a core reliability invariant: `locald` keeps the `# BEGIN locald` / `# END locald` section converged automatically as catalog state changes, and `locald admin sync-hosts` exists only as a manual recovery command.

- **Strict rendering and atomic replacement (`crates/locald-hosts`)**: `HostSet` validates canonical lowercase exact hostnames (rejecting wildcards, IP literals, invalid labels, and files above 1 MiB). `replace_hosts_file` and `replace_hosts_file_if_unchanged` anchor all operations to an opened parent directory descriptor (`dirfd`), reject symlinks (`O_NOFOLLOW`) and non-regular files, preserve ownership/permissions/metadata, `fsync` a same-directory temporary file, atomically exchange it with `/etc/hosts`, verify the displaced inode (CAS concurrent-write detection, restoring a concurrent writer rather than clobbering it), and `fsync` the parent directory.
- **Serialized complete-set publication**: `CatalogPublicationStore::sync_hosts` serializes every complete-set write alongside the catalog journal so an older configuration generation can never overwrite a newer one.
- **Platform behavior**:
  - **macOS**: `DomainIndex::macos_hosts_domain_names()` omits `localhost` and all `*.localhost` names (which macOS resolves natively) and publishes only custom non-`.localhost` service claims through `locald-helper` (`sync_hosts`).
  - **Linux**: `DomainIndex::hosts_domain_names()` publishes exact service claims through `locald-shim admin sync-hosts` (built-in platform fallbacks use `.localhost`, and retired `.local` platform aliases are stripped on catalog load).
  - **Sandbox mode**: Uses `SandboxHostSetWriter` (no-op; never touches `/etc/hosts`).

## 6. TLS and SNI Authorization

`locald` implements pure-Rust TLS using `rcgen` and `rustls` (`ring` crypto provider), with no `openssl` or `mkcert` dependency:

- **Root CA storage**: `rootCA.pem` (`0644`) and `rootCA-key.pem` (`0600`) live under `~/Library/Application Support/locald/certs/` (`0700`) on macOS and `~/.locald/certs/` on Linux.
- **SNI authorization gate (`crates/locald-server/src/tls.rs`)**: Every TLS handshake runs `owned_server_name` against a fresh `SharedDomainIndex` snapshot **before** consulting `CertManager`'s in-memory leaf cache. Unowned SNIs, IP literals, and removed claims are rejected immediately without reusing cached leaves. Concrete hostnames matched by a single-label wildcard share a single finite `*.suffix` leaf certificate so arbitrary subdomain probes cannot grow the cache without bound.
- **System trust store**:
  - **macOS (`crates/locald-utils/src/macos_trust.rs`)**: `sudo locald admin setup` (also invoked by `locald trust`) validates/repairs Root CA permissions, installs the exact DER certificate into `/Library/Keychains/System.keychain` with administrative root trust policy, and verifies HTTPS evaluation as the intended console user.
  - **Linux (`crates/locald-utils/src/linux_trust.rs`)**: `sudo locald admin setup` (also invoked by `locald trust`) repairs `~/.locald/certs/` ownership and permissions (`0700` dir, `0600` key, `0644` cert) using OSTree-safe descriptor-anchored operations, atomically installs the Root CA anchor into the active distribution trust store (Debian/Ubuntu, Fedora/RHEL, Arch, or openSUSE) and verifies exact DER membership in the compiled system bundle (with read-only compiled-bundle verification fallback for declarative distributions such as NixOS and Alpine), plus best-effort privilege-dropped browser NSS synchronization via `certutil`.

## 7. Notify Socket (`sd_notify`)

On Linux only, `boot/listeners.rs` starts `locald_utils::notify::NotifyServer` on a Unix datagram socket (`NOTIFY_SOCKET`) and reads sender PIDs via `SO_PEERCRED`. On macOS the notify server is not started. Even on Linux, `READY=1` datagrams are non-authoritative compatibility input and never override a service's `ReadinessRequirement` (see [Architecture: Health Checks](/internals/architecture/health/)).
