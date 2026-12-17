---
stage: withdrawn
---

<!-- exo:35 ulid:01krkpxdvt9mmantn6ac7hs8wb -->

# RFC 35: Advanced Proxying Strategy

## Withdrawal Note

Withdrawn: never built (`locald-server` routes by Host header over HTTP/1.1 without path-based routing, HTTP/2 ALPN, or HTTP/3). Preserved as historical context if path-based routing is ever proposed fresh.

# RFC: Advanced Proxying Strategy

## 1. Summary

Support path-based routing and modern protocols (H2/H3).

## 2. Motivation

Simple port mapping isn't enough for microservices.

## 3. Detailed Design

Route `/api` to Service A. Support HTTP/2.

### Terminology

- **Path-based Routing**: Routing based on URL path.

### User Experience (UX)

Production-like environment locally.

### Architecture

Proxy logic update.

### Implementation Details

`pingora` or `hyper`.

## 4. Drawbacks

- Complexity.

## 5. Alternatives

- Nginx.

## 6. Unresolved Questions

None.

## 7. Future Possibilities

None.
