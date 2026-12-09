/** The **registries** the deployment pulls images from (`specs/feature-sandboxed-containers.md` §8.3).
 *
 * The same shape as the providers' tab, and for the same reason: a private registry needs a token, and
 * the harness's habit for a secret is a `${VAR}` **reference** to a variable of the harness process —
 * expanded when a pull runs, never written to the file and never sent to this page. The list lives beside
 * the image catalogue it belongs to (`<db>/container-images/registries.yml`), and a pull reads it every
 * time, so an entry edited here is in force for the next pull rather than the next restart.
 */

import { useEffect, useState } from 'react';

export default function RegistriesTab({ client }) {
  const [registries, setRegistries] = useState(() => client.getRegistries());
  const [name, setName] = useState('');
  const [url, setUrl] = useState('');
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);

  const refresh = () => setRegistries(client.getRegistries());

  useEffect(() => {
    client.loadRegistries().then(() => refresh()).catch(() => {});
  }, [client]);

  // Picking a row loads it into the form; a `${VAR}` is safe to show, because it is a reference.
  const pick = (entry) => {
    setName(entry.name ?? '');
    setUrl(entry.url ?? '');
    setUsername(entry.username ?? '');
    setPassword(entry.password ?? '');
    setError('');
  };

  const blank = () => {
    setName('');
    setUrl('');
    setUsername('');
    setPassword('');
    setError('');
  };

  const save = async () => {
    if (!name.trim()) {
      setError('A registry needs a name (the host it is for, or a label of your own).');
      return;
    }
    setBusy(true);
    const res = await client.saveRegistry({ name: name.trim(), url, username, password });
    setBusy(false);
    if (!res || res.status !== 'ok') {
      setError((res && res.error) || 'Could not save the registry.');
      return;
    }
    setError('');
    refresh();
  };

  const remove = async () => {
    if (!name.trim()) return;
    setBusy(true);
    const res = await client.deleteRegistry(name.trim());
    setBusy(false);
    if (res && res.status === 'error') {
      setError(res.error);
      return;
    }
    blank();
    refresh();
  };

  return (
    <>
      <div className="modal__body settings__grid">
        <p className="provider-settings__intro">
          The harness pulls images from public registries with no configuration at all. A private one is
          declared here: the host it is for, and a user name and token given as{' '}
          <code>${'{ENV_VAR}'}</code> references, so the secret stays in the harness&rsquo;s environment.
        </p>

        <div className="settings__field">
          <label className="modal__label" htmlFor="registry-name">Name</label>
          <input
            id="registry-name"
            className="modal__input"
            placeholder="e.g. ghcr.io"
            value={name}
            onChange={(e) => setName(e.target.value)}
          />
        </div>

        <div className="settings__field">
          <label className="modal__label" htmlFor="registry-url">URL</label>
          <input
            id="registry-url"
            className="modal__input"
            placeholder="https://ghcr.io"
            value={url}
            onChange={(e) => setUrl(e.target.value)}
          />
        </div>

        <div className="settings__field">
          <label className="modal__label" htmlFor="registry-user">User name</label>
          <input
            id="registry-user"
            className="modal__input"
            placeholder="${GHCR_USER}"
            value={username}
            onChange={(e) => setUsername(e.target.value)}
          />
        </div>

        <div className="settings__field">
          <label className="modal__label" htmlFor="registry-password">Password / token</label>
          <input
            id="registry-password"
            className="modal__input"
            placeholder="${GHCR_TOKEN}"
            value={password}
            onChange={(e) => setPassword(e.target.value)}
          />
        </div>
        <p className="provider-settings__hint">
          A <code>${'{ENV_VAR}'}</code> reference, never the secret itself. Leave the token empty for a
          registry that needs no credentials.
        </p>

        {error && <p className="modal__error" role="alert">{error}</p>}

        {registries.length > 0 && (
          <>
            <div className="model-settings__heading">
              <span className="modal__label">Declared registries</span>
            </div>
            <ul className="model-settings__list" aria-label="Registries">
              {registries.map((entry) => (
                <li key={entry.name} className="model-settings__item">
                  <button type="button" className="model-settings__row" onClick={() => pick(entry)}>
                    <span className="model-settings__name">{entry.name}</span>
                    <span className="model-settings__meta">
                      {entry.host}
                      {entry.passwordSet ? ' · token' : ''}
                    </span>
                  </button>
                </li>
              ))}
            </ul>
          </>
        )}

        {registries.length === 0 && (
          <p className="provider-settings__intro" role="status">
            No registries declared. Public images pull with no configuration; add one above for a private
            registry.
          </p>
        )}
      </div>

      <footer className="modal__footer">
        <button type="button" className="modal__cancel" onClick={remove} disabled={!name.trim() || busy}>Delete</button>
        <button type="button" className="modal__cancel" onClick={blank} disabled={busy}>New</button>
        <button type="button" className="modal__create" onClick={save} disabled={busy}>Save</button>
      </footer>
    </>
  );
}
