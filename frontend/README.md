# Harness Frontend

A small React application built with [Vite](https://vite.dev/).

## Offline-first

The build bundles every JavaScript and CSS file into **local** assets — nothing
is linked from a CDN (`base: './'`), so the served application works fully
offline.

## Structure

The app is a three-pane shell (`App.jsx`) over one pub/sub store (`client.js`):

```mermaid
flowchart TD
  App["App.jsx — 3-pane shell"] --> Sessions["SessionsPanel<br/>brand · workspaces · sessions · ⚙ Settings"]
  App --> Center["ConversationPanel<br/>the active session"]
  App --> Notebook["Notebook (placeholder)<br/>footer: theme combobox"]
  Center --> TodoPanel["TodoPanel<br/>read-only task list (top band)"]
  Center --> GoalPanel["GoalPanel<br/>active-goal bar + goals modal"]
  Center --> ModelSelect["ModelSelect<br/>backend model registry"]
  Center --> Chat["Chat<br/>messages + packed composer"]
  Chat --> Composer["composer box<br/>task list · goal band · editor<br/>model + send/stop toolbar"]
```

- **`client.js` — `HarnessClient`** — the single store: workspaces, sessions, live
  `rows`, goals, the agent's `todos`, the model registry, and usage. It talks REST (`/api/*`) and keeps one
  WebSocket open for the **active** session; every change calls `notify()`, so
  components re-render from the latest state and never poll.
- **`hooks.js`** — `useStore` / `useSession` bind a component to that store.
- **`rows.js`** — `applyEvent` folds the live event stream into the visible rows
  (per-token thinking/content deltas merge into one row each), and `visibleRows`
  hides the engine's internal context injections (the temporal anchor, the telemetry
  snapshots, and the `<system-reminder>` workspace-instruction frames) so they never
  appear as chat bubbles.
- **Styling** — user and assistant turns share one bubble style; the user turn is
  right-aligned rather than a different colour, and both span the conversation column.
  Every **division** of the chat (a user message, a thinking phase, a reply, a tool
  call, a tool result) carries a slightly more intense background, stepping through
  three small intensities so a new division always looks different from the one before
  it; the conversation header reads `session name| /workspace/directory`.
  The bubble's fill appears only on **hover** (the prose is always readable, and only
  the background changes, so nothing reflows), and a small right-aligned **copy button**
  sits just below each division, revealed with the same hover.
  Prose renders as Markdown; the bulky rows — the `think` row, tool calls and tool
  results — are collapsible `<details>` blocks that start closed, so a long turn stays
  scannable.
  While the active turn is still reasoning, the collapsed thinking row previews the
  newest ~120 characters of the stream: it grows from the **left** of the free space
  and, once it overflows, is clipped on the left so the tail stays visible; the preview
  disappears once the turn settles. Scrollbars use one
  app-wide style (a slim themed thumb) and reserve their lane
  (`scrollbar-gutter: stable`), so a bar never covers or crops the text.
- **Theming — `theme.js` + `ThemeSelect.jsx`** — the app ships **dark** (default) and
  **light**. Every colour is a CSS custom property in `index.css`: one `:root` block
  for dark, one `[data-theme="light"]` override, consumed by all the component
  stylesheets. The choice is a browser preference (not session state), stored in
  `localStorage['harness.theme']` and applied to `<html data-theme="…">` before the
  first paint (`index.html` carries a tiny inline copy of that read); the combobox at
  the very bottom of the notebook panel applies and saves a new choice.
- **Components** — `SessionsPanel` (navigation, the `handyman-harness` brand and the
  Settings button; creating a session
  selects it), `ConversationPanel` (active session: connection, status bar — message
  count + context occupancy against the window —
  empty and disabled until a session is selected, since a fresh page auto-selects
  nothing),
  `Chat` + `MessageItem` (presentation-only; prose rows render Markdown through
  `Markdown.jsx` / react-markdown, tool rows stay plain; per-turn copy button backed by
  `clipboard.js`; the composer is one rounded box whose stacked header bands are the
  agent's task list and the goal strip, with the
  borderless editor below them and a footer toolbar holding the model selector at the
  left and Send/Stop at the right), `TodoPanel` (the read-only task list the agent's
  `todo_write` tool maintains — it sits above the goal strip, grows upward and folds
  from its summary), `GoalPanel`, `ModelSelect`,
  `ModelSettingsModal` (per-model context size / vision → `models-settings.yml`),
  `WorkspaceModal`, `Menu`, `ThemeSelect`, and the placeholder `Notebook`.

The full component tree and data-flow diagrams live in
[`docs/architecture.md`](../docs/architecture.md#frontend).

## Scripts

```sh
npm install      # install dependencies
npm run dev      # Vite dev server (UI work; it has no /api backend)
npm run build    # emit static assets into ./build
npm run preview  # locally preview the production build
npm test         # run the frontend tests (vitest)
```

## Serving

The compiled `build/` directory is embedded into the `harness-httpd` Rust
binary at compile time. Build the frontend **before** building Rust:

```sh
cd frontend && npm install && npm run build
cd .. && cargo run --bin handyman-harness
```
