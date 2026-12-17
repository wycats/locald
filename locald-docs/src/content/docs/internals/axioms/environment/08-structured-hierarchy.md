---
title: "Axiom 10: Structured Service Hierarchy"
---


**Services are not isolated entities; they exist within a context.**

The system understands and represents the hierarchy of **System > Project > Service**, keeping system utilities distinct from user projects while allowing optional parent configuration inheritance.

## Implications

- **System Services**: The tools that run the environment (Dashboard, Docs, System Plane) are distinct from the user projects being developed.
- **Project Identity**: Each project checkout (including Git worktrees, which receive `<slug>.on.<project-domain>`) is a first-class unit with its own lifecycle, availability (`Always On` / demand leases), and logs.
- **Config Inheritance**: Configuration cascades cleanly from Global (`~/.config/locald/config.toml`) through optional parent context/workspace files (`.locald.toml`, `locald.workspace.toml`) down to project `locald.toml`, with tracked provenance.
- **Navigation**: The UI reflects `System > Project > Service` (grouping sibling worktrees cleanly) without requiring extra constellation abstractions.

