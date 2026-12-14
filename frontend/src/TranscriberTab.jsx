/** Audio-transcription settings: the feature switch and the whisper.cpp server URL.
 *
 *  The recording itself never passes through this tab (or through the database): the composer
 *  forwards it, once, through the harness to the configured server, and the returned text lands
 *  in the message box for the operator to send when they choose.
 */

import { useEffect, useState } from 'react';

const DEFAULT_URL = 'http://127.0.0.1:1929';

export default function TranscriberTab({ client }) {
  const current = client?.getTranscriberSettings?.() ?? {};
  const [enabled, setEnabled] = useState(Boolean(current.enabled));
  const [url, setUrl] = useState(current.url ?? DEFAULT_URL);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [saved, setSaved] = useState(false);

  useEffect(() => {
    let cancelled = false;
    if (!client?.loadTranscriberSettings) return undefined;
    client
      .loadTranscriberSettings()
      .then((res) => {
        if (cancelled) return;
        if (!res || res.status !== 'ok') {
          setError((res && res.error) || 'Could not load the transcriber settings.');
          return;
        }
        setEnabled(Boolean(res.enabled));
        setUrl(res.url ?? DEFAULT_URL);
      })
      .catch(() => {
        if (!cancelled) setError('Could not load the transcriber settings.');
      });
    return () => {
      cancelled = true;
    };
  }, [client]);

  const save = async () => {
    if (!client?.saveTranscriberSettings) return;
    setBusy(true);
    setError('');
    setSaved(false);
    try {
      const res = await client.saveTranscriberSettings({ enabled, url });
      if (!res || res.status !== 'ok') {
        setError((res && res.error) || 'Could not save the transcriber settings.');
        return;
      }
      setEnabled(Boolean(res.enabled));
      setUrl(res.url ?? url);
      setSaved(true);
    } catch {
      setError('Could not save the transcriber settings.');
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <div className="modal__body settings__grid">
        <p className="transcriber-settings__intro">
          Hold the microphone button beside <strong>Send</strong> to record. On release, the
          harness forwards the recording to the configured whisper.cpp server and puts the
          returned text in the message box, ready to send later. The audio is{' '}
          <strong>not stored</strong> by the harness.
        </p>

        <div className="settings__field settings__field--wide">
          <label className="modal__label" htmlFor="transcriber-url">
            Transcriber server URL
          </label>
          <input
            id="transcriber-url"
            className="modal__input"
            type="url"
            placeholder={DEFAULT_URL}
            value={url}
            onChange={(event) => {
              setUrl(event.target.value);
              setSaved(false);
            }}
          />
          <p className="transcriber-settings__hint">
            Base URL of the whisper.cpp server; the harness posts each recording to{' '}
            <code>/inference</code> under it.
          </p>
        </div>

        <div className="settings__field">
          <label className="transcriber-settings__check" htmlFor="transcriber-enabled">
            <input
              id="transcriber-enabled"
              type="checkbox"
              checked={enabled}
              onChange={(event) => {
                setEnabled(event.target.checked);
                setSaved(false);
              }}
            />
            Enable audio transcription
          </label>
        </div>

        {error && (
          <p className="modal__error" role="alert">
            {error}
          </p>
        )}
        {saved && !error && (
          <p className="transcriber-settings__saved" role="status">
            Saved.
          </p>
        )}
      </div>

      <footer className="modal__footer">
        <button type="button" className="modal__create" onClick={save} disabled={busy}>
          {busy ? 'Saving…' : 'Save transcriber'}
        </button>
      </footer>
    </>
  );
}
