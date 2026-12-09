import { useState } from 'react';
import FrameModal from '../FrameModal.jsx';
import { TurnActions } from './TurnActions.jsx';

/// A frame the model was given, in one line, with its text behind a **Details** button.
///
/// The workspace instructions (`AGENTS.md` and its deltas) and the system prompt are the
/// operator's business — "what rules is it running under, and when did they arrive?" — but their
/// text is long and would flood the conversation, so the row states the facts (which files, how
/// many characters) and the button opens the exact frame the model read **in a dialog**: inline, a
/// system prompt would push the whole conversation down for something a reader consults once. The
/// injected context the *engine* writes (the per-step anchors, the runtime snapshots) has no row at
/// all: it is not conversation, and the API still carries it.
export function DetailsNote({ icon, label, detail, text, copyLabel, modalTitle }) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <div className="msg__bubble msg__bubble--note">
        <span className="msg__note-icon" aria-hidden="true">{icon}</span>
        <span className="msg__note-label">{label}</span>
        {detail && <span className="msg__note-detail">{detail}</span>}
        <button
          type="button"
          className="msg__details-toggle"
          aria-haspopup="dialog"
          onClick={() => setOpen(true)}
        >
          Details
        </button>
      </div>
      <TurnActions text={text} label={copyLabel} />
      {open && (
        <FrameModal
          title={modalTitle ?? label}
          detail={detail}
          text={text}
          onClose={() => setOpen(false)}
        />
      )}
    </>
  );
}

/// A note row: something the harness did on its own — today, a background-job notice and
/// the workspace instructions being injected — rendered in one line, because the reader
/// needs to know *that* it happened, not what it said.
export function ContextNote({ icon, label, detail, text, copyLabel }) {
  return (
    <>
      <div className="msg__bubble msg__bubble--note">
        <span className="msg__note-icon" aria-hidden="true">{icon}</span>
        <span className="msg__note-label">{label}</span>
        {detail && <span className="msg__note-detail">{detail}</span>}
      </div>
      <TurnActions text={text} label={copyLabel} />
    </>
  );
}
