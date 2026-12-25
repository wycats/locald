---
title: Frontend Development
description: Running Vite, Next.js, SvelteKit, and Astro dev servers behind locald HTTPS and HTTP/2.
---

Frontend dev servers (Vite, Next.js, SvelteKit, Astro) run directly as host `exec` services in `locald`, receiving a dynamic `$PORT` and serving over trusted `.localhost` HTTPS with HTTP/2 and WebSocket HMR.

## Passing `$PORT` to Your Dev Server

`locald` assigns a free port and exports it in `PORT`. Make sure your dev server binds to it instead of a hardcoded default.

### Vite (and SvelteKit / Astro)

Pass `--port $PORT` in `locald.toml`:

```toml
[services.web]
command = "pnpm dev --port $PORT --strictPort"
workdir = "./frontend"
```

Or read `process.env.PORT` in `vite.config.ts`:

```typescript
export default defineConfig({
  server: {
    port: process.env.PORT ? Number.parseInt(process.env.PORT, 10) : 5173,
    strictPort: true,
  },
});
```

### Next.js

Pass `-p $PORT` (or `--port $PORT`) in `locald.toml`:

```toml
[services.web]
command = "pnpm dev --port $PORT"
```

## Connecting to Backend Services

`locald` routes services by hostname (not by URL path). There are two clean ways to connect a frontend to a sibling `api` service:

### 1. Direct HTTPS Origin (`${services.api.origin}`)

Inject the backend's resolved origin so the same `locald.toml` works in both your main checkout (`https://api.my-app.localhost`) and linked Git worktrees (`https://api.billing-v2.on.my-app.localhost`):

```toml
[services.web]
command = "pnpm dev --port $PORT"
depends_on = ["api"]
domains = ["@"]

[services.web.env]
NEXT_PUBLIC_API_URL = "${services.api.origin}"
```

Because `web` and `api` use distinct subdomains, configure CORS on `api` to allow the active frontend origin.

### 2. Dev-Server Proxy (`${services.api.url}`)

To keep API requests same-origin with no CORS setup, proxy `/api` from your frontend dev server to `api`'s internal loopback URL:

```toml
[services.web.env]
API_URL = "${services.api.url}"
```

```typescript
// vite.config.ts
export default defineConfig({
  server: {
    proxy: {
      "/api": {
        target: process.env.API_URL || "http://127.0.0.1:3000",
        changeOrigin: true,
      },
    },
  },
});
```

## WebSockets and HMR

`locald` negotiates HTTP/2 for ordinary HTTPS requests and tunnels HTTP/1.1 `Upgrade: websocket` handshakes so Vite and Next.js HMR stay connected.

If a Vite-based tool tries to connect its HMR WebSocket directly to the internal `$PORT` instead of port `443`, pin `clientPort: 443` in `vite.config.ts`:

```typescript
export default defineConfig({
  server: {
    hmr: {
      protocol: "wss",
      clientPort: 443,
    },
  },
});
```

## Static Sites (`type = "site"`)

For a built static bundle (such as documentation or a compiled SPA), use `type = "site"` instead of keeping a dev server process running:

```toml
[services.docs]
type = "site"
path = "./dist"
build = "pnpm build"
```
