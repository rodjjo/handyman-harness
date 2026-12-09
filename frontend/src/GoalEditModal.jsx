// The **edit** dialog for one goal.
//
// A goal's *objective* is the whole of it — what the agent works on, round after round — and the
// management modal is where the operator tends their goals. Rewriting it in place would have meant
// a text box inside a list row that already carries a phase, a blocker and four buttons; a modal
// gives the wording the room it deserves, the same shape the queued-message, skill and MCP editors
// use: the text, Save and Cancel, Escape cancelling like every other dialog here.
//
// It edits a *copy*: nothing is sent until Save, so cancelling is total. The goal's `revision` is
// sent with the new text, so the server answers a conflict (409) rather than letting one operator's
// wording silently overwrite another's — that refusal is shown **in the dialog**, with the text the
// operator typed still there to copy or retry.
//
// A goal the agent is *currently* working on cannot be rewritten: the round in flight read the
// objective to build its work, so the server refuses with a sentence and the dialog says so.

import { useEffect, useState } from 'react';

export default function GoalEditModal({ goal, onSave, onCancel }) {
  const [objective, setObjective] = useState(goal?.objective ?? '');
  const [error, setError] = useState('');
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    const onKey = (event) => {
      if (event.key === 'Escape') onCancel?.();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onCancel]);

  if (!goal) return null;

  const save = async (event) => {
    event.preventDefault();
    const text = objective.trim();
    if (!text || saving) return;
    setSaving(true);
    setError('');
    const result = await onSave?.(text);
    setSaving(false);
    // The panel closes the dialog on success; a refusal leaves it open with the reason on screen
    // (and the wording intact), because retrying or copying it is the operator's next move.
    if (result?.status === 'error' || result?.error) setError(result.error || 'The goal could not be saved.');
  };

  return (
    <div className="modal-overlay" role="dialog" aria-modal="true" aria-label="Edit goal">
      <form className="modal modal--goal-edit" onSubmit={save}>
        <header className="modal__header">
          <h2 className="modal__title">Edit goal</h2>
          <button type="button" className="modal__close" onClick={onCancel} aria-label="Close">×</button>
        </header>

        <div className="modal__body modal__body--goal-edit">
          <label className="modal__label" htmlFor="goal-edit-objective">Objective</label>
          <textarea
            id="goal-edit-objective"
            className="modal__input goal-edit__text"
            value={objective}
            rows={5}
            autoFocus
            placeholder="What should the agent achieve?"
            onChange={(event) => setObjective(event.target.value)}
          />
          <p className="goal-edit__hint">
            The agent works on this wording from the next round on.
          </p>
          {error && <p className="goal-edit__error" role="alert">{error}</p>}
        </div>

        <footer className="modal__footer">
          <button type="button" className="modal__cancel" onClick={onCancel}>Cancel</button>
          <button type="submit" className="modal__create" disabled={objective.trim() === '' || saving}>
            {saving ? 'Saving…' : 'Save'}
          </button>
        </footer>
      </form>
    </div>
  );
}
