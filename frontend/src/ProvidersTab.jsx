/** The declared providers: where the harness can send, and how it authenticates.
 *
 * A provider is one OpenAI-compatible endpoint — a base URL and, when it wants one, an API key.
 * The key is a `${ENV_VAR}` **reference**: it is expanded from the harness's environment at request
 * time, so the secret never has to be written to `models-settings.yml` and never travels to this
 * page (the list shows only whether one is set).
 */

import { useEffect, useState } from 'react';

export default function ProvidersTab({ client }) {
  const [providers, setProviders] = useState(() => client.getProviders());
  const [id, setId] = useState('');
  const [name, setName] = useState('');
  const [baseUrl, setBaseUrl] = useState('');
  const [apiKey, setApiKey] = useState('');
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);

  const refresh = () => setProviders(client.getProviders());

  // Load the registry once so the list is populated on first open.
  useEffect(() => {
    client.loadProviders().then(() => refresh()).catch(() => {});
  }, [client]);

  // Select a provider and load its current values into the form.
  const pick = (nextId) => {
    setId(nextId);
    const found = providers.find((p) => p.id === nextId);
    setName(found?.name ?? '');
    setBaseUrl(found?.baseUrl ?? '');
    // The stored value is the reference itself, which is safe to show: only a `${VAR}` is ever
    // accepted, so it is not a secret.
    setApiKey(found?.apiKey ?? '');
    setError('');
  };

  const blank = () => {
    setId('');
    setName('');
    setBaseUrl('');
    setApiKey('');
    setError('');
  };

  const save = async () => {
    const providerId = id.trim();
    if (!providerId) {
      setError('A provider id is required.');
      return;
    }
    if (!baseUrl.trim()) {
      setError('A base URL is required.');
      return;
    }
    setBusy(true);
    const res = await client.saveProvider({ id: providerId, name, baseUrl, apiKey });
    setBusy(false);
    if (!res || res.status !== 'ok') {
      setError((res && res.error) || 'Could not save the provider.');
      return;
    }
    setError('');
    refresh();
  };

  const remove = async () => {
    const providerId = id.trim();
    if (!providerId) return;
    setBusy(true);
    await client.deleteProvider(providerId);
    setBusy(false);
    blank();
    refresh();
  };

  // Re-collect every provider's model registry (bypassing the backend's TTL cache).
  const refreshProvider = async () => {
    setBusy(true);
    await client.loadProviders({ refresh: true });
    setBusy(false);
    refresh();
  };

  return (
    <>
      <div className="modal__body settings__grid">
        <p className="provider-settings__intro">
          The harness talks to one or more OpenAI-compatible endpoints. A session picks a provider
          and one of its models; the API key stays in the environment, as a{' '}
          <code>${'{ENV_VAR}'}</code> reference.
        </p>

        <div className="settings__field">
          <label className="modal__label" htmlFor="provider-id">Provider id</label>
          <input
            id="provider-id"
            className="modal__input"
            placeholder="e.g. local-llama"
            value={id}
            onChange={(e) => pick(e.target.value)}
          />
        </div>

        <div className="settings__field">
          <label className="modal__label" htmlFor="provider-name">Name</label>
          <input
            id="provider-name"
            className="modal__input"
            placeholder="Shown in the model picker"
            value={name}
            onChange={(e) => setName(e.target.value)}
          />
        </div>

        <div className="settings__field">
          <label className="modal__label" htmlFor="provider-key">API key reference</label>
          <input
            id="provider-key"
            className="modal__input"
            placeholder="${OPENROUTER_API_KEY}"
            value={apiKey}
            onChange={(e) => setApiKey(e.target.value)}
          />
        </div>

        <div className="settings__field settings__field--wide">
          <label className="modal__label" htmlFor="provider-url">Base URL</label>
          <input
            id="provider-url"
            className="modal__input"
            placeholder="http://127.0.0.1:1234/v1"
            value={baseUrl}
            onChange={(e) => setBaseUrl(e.target.value)}
          />
        </div>
        <p className="provider-settings__hint">
          A <code>${'{ENV_VAR}'}</code> reference, never the secret itself — a literal key is refused.
          Leave it empty for an endpoint that needs no key.
        </p>

        {error && <p className="modal__error" role="alert">{error}</p>}

        {providers.length > 0 && (
          <>
            <div className="model-settings__heading">
              <span className="modal__label">Declared providers</span>
              <button type="button" className="model-settings__refresh" onClick={refreshProvider} disabled={busy}>
                Refresh
              </button>
            </div>
            <ul className="model-settings__list" aria-label="Providers">
              {providers.map((p) => (
                <li key={p.id} className="model-settings__item">
                  <button type="button" className="model-settings__row" onClick={() => pick(p.id)}>
                    <span className="model-settings__name">{p.label || p.id}</span>
                    <span className="model-settings__meta">
                      {p.baseUrl}
                      {p.hasApiKey ? ' · key' : ''}
                      {' · '}
                      {p.models.length} model{p.models.length === 1 ? '' : 's'}
                    </span>
                  </button>
                </li>
              ))}
            </ul>
          </>
        )}

        {providers.length === 0 && (
          <p className="provider-settings__intro" role="status">
            No providers yet. Add one above; a session cannot run until it has a provider and a model.
          </p>
        )}
      </div>

      <footer className="modal__footer">
        <button type="button" className="modal__cancel" onClick={remove} disabled={!id.trim() || busy}>Delete</button>
        <button type="button" className="modal__cancel" onClick={blank} disabled={busy}>New</button>
        <button type="button" className="modal__create" onClick={save} disabled={busy}>Save</button>
      </footer>
    </>
  );
}
