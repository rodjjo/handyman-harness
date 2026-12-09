/** The system prompt the agent runs with (the third tab). */

import { useEffect, useState } from 'react';

export default function SystemPromptTab({ client }) {
  const [prompt, setPrompt] = useState('');
  const [defaultPrompt, setDefaultPrompt] = useState('');
  const [custom, setCustom] = useState(false);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const [saved, setSaved] = useState(false);

  const apply = (res) => {
    if (!res || res.status !== 'ok') {
      setError((res && res.error) || 'Could not load the system prompt.');
      return;
    }
    setError('');
    setPrompt(res.prompt ?? '');
    setDefaultPrompt(res.default ?? '');
    setCustom(Boolean(res.custom));
  };

  useEffect(() => {
    let cancelled = false;
    client
      .loadSystemPrompt()
      .then((res) => {
        if (!cancelled) apply(res);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [client]);

  const save = async () => {
    setBusy(true);
    setSaved(false);
    const res = await client.saveSystemPrompt({ prompt });
    setBusy(false);
    apply(res);
    setSaved(true);
  };

  // Drop the custom prompt: the harness's own default applies again (and comes back into
  // the textarea, so what is in force is always what is shown).
  const reset = async () => {
    setBusy(true);
    setSaved(false);
    const res = await client.saveSystemPrompt({ reset: true });
    setBusy(false);
    apply(res);
    setSaved(true);
  };

  return (
    <>
      <div className="modal__body settings__grid">
        <p className="system-prompt__intro">
          This prompt is sent with every request. It is read at the start of each turn, so a change
          lands on the next message — no restart. It is the <strong>fixed</strong> part of the
          system prompt: the harness then appends what each registered tool says about when to use
          it, and one line naming the session&apos;s workspace, so you do not need to repeat either
          here.
        </p>

        <div className="settings__field settings__field--full">
          <label className="modal__label" htmlFor="system-prompt">
            System prompt{custom ? ' · custom' : ' · default'}
          </label>
          <textarea
            id="system-prompt"
            className="modal__input system-prompt__textarea"
            rows={18}
            placeholder="You are a helpful assistant…"
            value={prompt}
            onChange={(e) => {
              setPrompt(e.target.value);
              setSaved(false);
            }}
          />
        </div>

        {error && <p className="modal__error" role="alert">{error}</p>}
        {saved && !error && <p className="system-prompt__saved" role="status">Saved.</p>}
        <p className="system-prompt__hint">
          The default is <code>{defaultPrompt.length}</code> characters; <em>Reset to default</em>{' '}
          restores it and deletes the saved prompt.
        </p>
      </div>

      <footer className="modal__footer">
        <button type="button" className="modal__cancel" onClick={reset} disabled={busy}>
          Reset to default
        </button>
        <button type="button" className="modal__create" onClick={save} disabled={busy || !prompt.trim()}>
          Save prompt
        </button>
      </footer>
    </>
  );
}
