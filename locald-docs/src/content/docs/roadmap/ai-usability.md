---
title: AI Usability
description: Coding-agent integration via CLI primitives, skills, and MCP.
---

`locald`'s coding-agent integration has shipped on `main`:

- Offline `locald config schema`, `locald config check [--json]`, and `locald capabilities --json`.
- Machine-readable everyday verbs (`locald up --json`, `locald status --json --no-start`, `locald logs --lines N --json`, `locald restart`).
- Canonical skills (`locald`, `locald-config`, explicit-only `locald-doctor`) installed via `locald ai install` and opt-in `locald ai setup`.
- Allow-listed stdio MCP server (`locald mcp`, registered via `locald ai install --mcp`) for hosts whose default shell sandbox blocks `/tmp/locald.sock`.
