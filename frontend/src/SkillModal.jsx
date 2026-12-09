// The skill editor — and the review card a pending agent suggestion opens into.
//
// One modal covers all three jobs because they are the same form over the same fields:
//
//   * `new`    — compose a skill from nothing (the tab's `+ New Skill`);
//   * `edit`   — rewrite an existing skill (a rename included: the panel sends the old
//                name as `previousName` and the backend moves the document, carrying the
//                workspace toggle across);
//   * `review` — read a staged agent proposal in full, adjust the wording, and approve it.
//
// The backend is the authority on what is *valid* (name shape, description length, a
// non-empty body), so a rejected save keeps this modal open and shows the backend's own
// sentence — the operator edits what is wrong instead of losing what they typed. The
// character counter is only a courtesy: it mirrors the 10–300 rule the backend enforces.

import { useEffect, useRef, useState } from 'react';

const TITLE = {
  new: 'New skill',
  edit: 'Edit skill',
  review: 'Review skill suggestion',
};

const SUBMIT = {
  new: 'Create skill',
  edit: 'Save changes',
  review: 'Approve skill',
};

/// The description bounds the backend enforces (spec §4.3) — shown live, not enforced here.
const DESCRIPTION_MIN = 10;
const DESCRIPTION_MAX = 300;

export default function SkillModal({ mode = 'edit', initial = {}, onSubmit, onClose }) {
  const [name, setName] = useState(initial.name ?? '');
  const [description, setDescription] = useState(initial.description ?? '');
  const [whenToUse, setWhenToUse] = useState(initial.whenToUse ?? '');
  const [instructions, setInstructions] = useState(initial.instructions ?? '');
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const nameRef = useRef(null);

  // A compose starts empty-handed, so put the cursor where the work starts.
  useEffect(() => {
    if (mode === 'new') nameRef.current?.focus();
  }, [mode]);

  // Escape closes (but not mid-save: a half-finished request would still land).
  useEffect(() => {
    const onKey = (event) => {
      if (event.key === 'Escape' && !busy) onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [busy, onClose]);

  const submit = async (event) => {
    event.preventDefault();
    if (busy) return;
    const payload = {
      name: name.trim(),
      description: description.trim(),
      whenToUse: whenToUse.trim(),
      instructions,
    };
    // The obvious mistakes are answered here so a typo does not need a round trip; every
    // other rule (the name's shape, an existing skill, the description bounds) is the
    // backend's call and comes back as `error`.
    if (!payload.name) return setError('A skill needs a name.');
    if (!payload.instructions.trim()) return setError('Skill instructions cannot be empty.');

    setBusy(true);
    setError('');
    const res = await onSubmit(payload);
    setBusy(false);
    if (res && res.status === 'ok') {
      onClose();
      return;
    }
    setError(res?.error || 'Could not save this skill.');
  };

  const review = mode === 'review';

  return (
    <div className="modal-overlay" role="dialog" aria-modal="true" aria-label={TITLE[mode]}>
      <form className="modal modal--skill" onSubmit={submit}>
        <header className="modal__header">
          <h2 className="modal__title">{TITLE[mode]}</h2>
          <button type="button" className="modal__close" onClick={onClose} aria-label="Close">×</button>
        </header>

        <div className="modal__body modal__body--skill">
          {/* A proposal is owed its provenance: who wrote it, when, and why. */}
          {review ? (
            <div className="skills__provenance">
              <p className="skills__provenance-line">
                Proposed by the agent{initial.generated ? ` · ${initial.generated}` : ''}
              </p>
              {initial.rationale ? <p className="skills__provenance-rationale">{initial.rationale}</p> : null}
            </div>
          ) : null}

          <label className="modal__label" htmlFor="skill-name">Name</label>
          <input
            id="skill-name"
            ref={nameRef}
            className="modal__input"
            value={name}
            placeholder="kebab-case-name"
            spellCheck={false}
            onChange={(e) => setName(e.target.value)}
          />
          <p className="skills__hint">Lowercase letters, digits and single hyphens (e.g. <code>database-migration</code>).</p>

          <label className="modal__label" htmlFor="skill-description">Description</label>
          <textarea
            id="skill-description"
            className="modal__input skills__textarea skills__textarea--short"
            value={description}
            rows={3}
            placeholder="What it does and when the agent should reach for it."
            onChange={(e) => setDescription(e.target.value)}
          />
          <p className={`skills__hint${description.trim().length < DESCRIPTION_MIN || description.trim().length > DESCRIPTION_MAX ? ' skills__hint--warn' : ''}`}>
            {description.trim().length} / {DESCRIPTION_MAX} characters (minimum {DESCRIPTION_MIN}) — this is what the catalog shows the agent.
          </p>

          <label className="modal__label" htmlFor="skill-when">When to use (optional)</label>
          <textarea
            id="skill-when"
            className="modal__input skills__textarea skills__textarea--short"
            value={whenToUse}
            rows={2}
            placeholder="Selection heuristics, e.g. when the task touches /migrations."
            onChange={(e) => setWhenToUse(e.target.value)}
          />

          <label className="modal__label" htmlFor="skill-instructions">Instructions (markdown)</label>
          <textarea
            id="skill-instructions"
            className="modal__input skills__textarea skills__textarea--body"
            value={instructions}
            rows={14}
            placeholder={'1. First step…\n2. Second step…'}
            spellCheck={false}
            onChange={(e) => setInstructions(e.target.value)}
          />

          {error ? <p className="modal__error" role="alert">{error}</p> : null}
        </div>

        <footer className="modal__footer">
          <button type="button" className="modal__cancel" onClick={onClose}>{review ? 'Dismiss' : 'Cancel'}</button>
          <button type="submit" className="modal__create" disabled={busy}>
            {busy ? 'Saving…' : SUBMIT[mode]}
          </button>
        </footer>
      </form>
    </div>
  );
}
