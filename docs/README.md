# Documentation

- **[overview.md](overview.md)** — the feature-to-crate map, the startup/tool-registration
  path, and the repository layout.
- **[architecture.md](architecture.md)** — how the workspace is structured and how the
  injected `harness-core` orchestrates the agent loop, how `harness-httpd` serves the
  frontend and the chat API/websocket, and how the frontend streams thinking vs.
  content.
- **[running.md](running.md)** — how to build, run, configure and deploy the server (from
  a checkout or the release tarball), plus the per-model settings (`models-settings.yml`).
- **[testing.md](testing.md)** — how to run the Rust, frontend, and end-to-end tests.
- **[regression-coverage.md](regression-coverage.md)** — the committed-test map that
  replaces the retired `temp/*.py` regression drivers, plus the browser-only behaviours
  they used to check.
- **[fix-flickering-regions.md](fix-flickering-regions.md)** — the two compositor defects
  and the shared-memory clip hole that make small regions of a `harness-display` desktop
  flicker: what each one is, where it lives, how it was fixed, and how to check it.
- **[core-feature-context-usage-and-compactation.md](core-feature-context-usage-and-compactation.md)**
  — the context/usage/compaction spec: heuristic pricing, Anchor-and-Delta metering,
  the two-stage compressor, persistence invariants, and the status bar.

How documentation in this project is organized and maintained.

## 1. Keep `README.md` clean and high-level

`README.md` (at the project root) is the first thing people see. Keep it clean, neat, and focused on a **general overview** of the project:
- What the project is and what it does
- Requirements, and how to install, build, and run it
- Basic usage examples
- A pointer to the `docs/` folder for deeper detail

Do not put deep, exhaustive, or implementation-level detail in `README.md` — link to `docs/` instead.

## 2. Keep the details in `docs/`

All detailed, evolving documentation lives in the `docs/` folder (at the project root), and is **always kept up to date** as the project changes.
- Implementation details, architecture, API reference, extended usage, etc. belong here.
- Whenever you change behavior, add a feature, or alter how something works, update the relevant file(s) under `docs/`.
- `docs/` is version controlled (it is not in `.gitignore`) — commit documentation changes alongside code changes.

## 3. Use Mermaid for diagrams

When a diagram would help (architecture, flow, sequence, state, etc.), express it with **Mermaid** inline in the Markdown rather than images or ASCII art:

````markdown
```mermaid
flowchart TD
  A[Client] --> B[Server]
  B --> C[Storage]
```
````

Mermaid renders natively in GitHub-flavored Markdown, so prefer it for diagrams.
