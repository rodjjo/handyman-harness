/** The per-model settings tab, keyed by the provider that serves the model. */

import { useEffect, useState } from 'react';

export default function ModelsTab({ client }) {
  const [providers, setProviders] = useState(() => client.getProviders());
  const [provider, setProvider] = useState('');
  const [id, setId] = useState('');
  const [contextLength, setContextLength] = useState('');
  const [vision, setVision] = useState(false);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);

  const refresh = () => {
    const list = client.getProviders();
    setProviders(list);
    return list;
  };

  // Load the registry once so the picker also offers the providers' models.
  useEffect(() => {
    client.loadProviders().then(() => refresh()).catch(() => {});
  }, [client]);

  const group = providers.find((p) => p.id === provider) || null;
  const models = group ? group.models : [];

  // Select a model and load its current values into the form.
  const pick = (nextProvider, nextId) => {
    setProvider(nextProvider);
    setId(nextId);
    const saved = client.getModelSetting(nextProvider, nextId);
    const merged = (providers.find((p) => p.id === nextProvider)?.models || []).find((m) => m.id === nextId);
    const ctx = saved?.context_length ?? merged?.contextLength;
    setContextLength(ctx ? String(ctx) : '');
    setVision(typeof saved?.vision === 'boolean' ? saved.vision : false);
    setError('');
  };

  const save = async () => {
    const name = id.trim();
    if (!provider) {
      setError('Pick a provider first.');
      return;
    }
    if (!name) {
      setError('Pick or type a model id.');
      return;
    }
    const parsed = contextLength.trim() === '' ? null : Number(contextLength);
    if (parsed !== null && (!Number.isFinite(parsed) || parsed <= 0)) {
      setError('Context size must be a positive number.');
      return;
    }
    setBusy(true);
    const res = await client.saveModelSetting({ provider, id: name, contextLength: parsed, vision });
    setBusy(false);
    if (!res || res.status !== 'ok') {
      setError((res && res.error) || 'Could not save the setting.');
      return;
    }
    setError('');
    refresh();
  };

  const remove = async () => {
    const name = id.trim();
    if (!provider || !name) return;
    setBusy(true);
    await client.deleteModelSetting(provider, name);
    setBusy(false);
    setContextLength('');
    setVision(false);
    refresh();
  };

  // Re-collect every provider's registry (bypassing the backend's TTL cache).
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
          A provider&apos;s <code>/models</code> response often omits the context window and whether
          the route accepts images. Record them here, per provider and model.
        </p>

        <div className="settings__field">
          <label className="modal__label" htmlFor="model-provider">Provider</label>
          <select
            id="model-provider"
            className="modal__input"
            value={provider}
            onChange={(e) => pick(e.target.value, '')}
          >
            <option value="">Pick a provider…</option>
            {providers.map((p) => (
              <option key={p.id} value={p.id}>{p.label || p.id}</option>
            ))}
          </select>
        </div>

        <div className="settings__field settings__field--wide">
          <label className="modal__label" htmlFor="model-id">Model</label>
          <input
            id="model-id"
            className="modal__input"
            list="model-ids"
            placeholder={provider ? 'Pick a model or type an id' : 'Pick a provider first'}
            disabled={!provider}
            value={id}
            onChange={(e) => pick(provider, e.target.value)}
          />
          <datalist id="model-ids">
            {models.map((m) => <option key={m.id} value={m.id} />)}
          </datalist>
        </div>

        <div className="settings__field">
          <label className="modal__label" htmlFor="model-context">Context size (tokens)</label>
          <input
            id="model-context"
            className="modal__input"
            inputMode="numeric"
            placeholder="e.g. 4096"
            value={contextLength}
            onChange={(e) => setContextLength(e.target.value)}
          />
        </div>

        <label className="modal__check">
          <input type="checkbox" checked={vision} onChange={(e) => setVision(e.target.checked)} />
          <span>Supports vision (image input)</span>
        </label>

        {error && <p className="modal__error" role="alert">{error}</p>}

        {provider && models.length > 0 && (
          <>
            <div className="model-settings__heading">
              <span className="modal__label">Configured &amp; available models</span>
              <button type="button" className="model-settings__refresh" onClick={refreshProvider} disabled={busy}>
                Refresh
              </button>
            </div>
            <ul className="model-settings__list" aria-label="Models">
              {models.map((m) => (
                <li key={m.id} className="model-settings__item">
                  <button type="button" className="model-settings__row" onClick={() => pick(provider, m.id)}>
                    <span className="model-settings__name">{m.id}</span>
                    <span className="model-settings__meta">
                      {m.contextLength ? `${m.contextLength.toLocaleString()} ctx` : 'ctx ?'}
                      {m.vision === true ? ' · vision' : ''}
                      {m.saved ? '' : ' · provider'}
                    </span>
                  </button>
                </li>
              ))}
            </ul>
          </>
        )}
      </div>

      <footer className="modal__footer">
        <button type="button" className="modal__cancel" onClick={remove} disabled={!id.trim() || busy}>Delete</button>
        <button type="button" className="modal__create" onClick={save} disabled={busy}>Save</button>
      </footer>
    </>
  );
}
