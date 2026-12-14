// The settings modal, opened from the sessions-panel footer. It has seven tabs:
//
//   * **Providers** — one OpenAI-compatible endpoint each: its base URL and, when it wants
//     one, its API key as a `${ENV_VAR}` **reference** expanded from the harness's
//     environment at request time. The secret never has to be written to
//     `models-settings.yml` and never travels to this page, which shows only whether one is
//     set.
//   * **Models** — the per-model settings the backend persists in
//     `models-settings.yml` (harness-database), so the operator can declare what an
//     OpenAI-compatible `/models` response often omits: the context window and whether
//     the route accepts image input. The model list is the union of the saved entries
//     and whatever the connected provider advertises, and a brand-new id can be typed
//     in for a model the provider does not list.
//   * **Path restrictions** — the agent's global filesystem policy the backend persists
//     in `path-restrictions.yml`. The agent may always read/write inside a session's
//     workspace; outside it, reads are allowed everywhere except the *blocked* paths, and
//     writes are refused except the runtime state. A block subtracts — it does not switch
//     to allow-list mode — but Landlock cannot hide a blocked entry's name, so the tab
//     also shows the listing-only roots that keep the directories around a block navigable.
//   * **System prompt** — the prompt every request carries, persisted in
//     `system-prompt.yml`. It is read at the start of each turn, so a change lands on the
//     next request; *Reset to default* drops the custom prompt so the harness's own one
//     applies again. This is also where the built-in prompt (what the agent is told about
//     the tools, and so which tools it reaches for) can be read and adjusted per
//     deployment.
//   * **Transcriber** — the hold-to-record button's target whisper.cpp server and its enable
//     switch (`transcriber-settings.yml`). The harness forwards each recording through its own
//     API and keeps no copy; the returned text fills the composer.
//   * **MCP** — the deployment's bridge to external Model Context Protocol servers
//     (`mcp-servers.yml`): every declared server with its status and the tools it bridges,
//     and the actions that govern it. It is *global* like the other tabs — one
//     declaration set serves every session — so it belongs here rather than in the
//     per-session notebook panel (see `McpPanel.jsx`).
//   * **Registries** — the container registries a pull authenticates against
//     (`<db>/container-images/registries.yml`, `specs/feature-sandboxed-containers.md` §8.3):
//     the provider tab's shape for the same reason, with the token as a `${VAR}` reference
//     read at each pull, so an entry edited here is in force for the next pull rather than
//     the next restart.

import { useState } from 'react';
import McpPanel from './McpPanel.jsx';
import ProvidersTab from './ProvidersTab.jsx';
import ModelsTab from './ModelsTab.jsx';
import PathRestrictionsTab from './PathRestrictionsTab.jsx';
import SystemPromptTab from './SystemPromptTab.jsx';
import RegistriesTab from './RegistriesTab.jsx';
import TranscriberTab from './TranscriberTab.jsx';

export default function ModelSettingsModal({ client, onClose }) {
  const [tab, setTab] = useState('providers');
  return (
    <div className="modal-overlay" role="dialog" aria-modal="true" aria-label="Settings">
      <div className="modal modal--settings">
        <header className="modal__header">
          <h2 className="modal__title">Settings</h2>
          <button type="button" className="modal__close" onClick={onClose} aria-label="Close">×</button>
        </header>

        <div className="modal__tabs" role="tablist" aria-label="Settings sections">
          <button
            type="button"
            role="tab"
            aria-selected={tab === 'providers'}
            className={`modal__tab${tab === 'providers' ? ' modal__tab--active' : ''}`}
            onClick={() => setTab('providers')}
          >
            Providers
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === 'models'}
            className={`modal__tab${tab === 'models' ? ' modal__tab--active' : ''}`}
            onClick={() => setTab('models')}
          >
            Models
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === 'paths'}
            className={`modal__tab${tab === 'paths' ? ' modal__tab--active' : ''}`}
            onClick={() => setTab('paths')}
          >
            Path restrictions
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === 'prompt'}
            className={`modal__tab${tab === 'prompt' ? ' modal__tab--active' : ''}`}
            onClick={() => setTab('prompt')}
          >
            System prompt
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === 'transcriber'}
            className={`modal__tab${tab === 'transcriber' ? ' modal__tab--active' : ''}`}
            onClick={() => setTab('transcriber')}
          >
            Transcriber
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === 'mcp'}
            className={`modal__tab${tab === 'mcp' ? ' modal__tab--active' : ''}`}
            onClick={() => setTab('mcp')}
          >
            MCP
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === 'registries'}
            className={`modal__tab${tab === 'registries' ? ' modal__tab--active' : ''}`}
            onClick={() => setTab('registries')}
          >
            Registries
          </button>
        </div>

        {tab === 'providers' && <ProvidersTab client={client} />}
        {tab === 'models' && <ModelsTab client={client} />}
        {tab === 'paths' && <PathRestrictionsTab client={client} />}
        {tab === 'prompt' && <SystemPromptTab client={client} />}
        {tab === 'transcriber' && <TranscriberTab client={client} />}
        {tab === 'registries' && <RegistriesTab client={client} />}
        {tab === 'mcp' && (
          // The panel brings its own toolbar and list; the body is the scrolling frame around it.
          <div className="modal__body modal__body--mcp">
            <McpPanel client={client} />
          </div>
        )}
      </div>
    </div>
  );
}
