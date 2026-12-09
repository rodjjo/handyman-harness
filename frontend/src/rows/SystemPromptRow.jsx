import { DetailsNote } from './Notes.jsx';

/// The `system_prompt` row: the prompt every request in the turn carries. It is never part of the
/// transcript, so this row is the conversation's only trace of it: the row says that it was injected
/// and how big it is, and the button opens it — the biggest single thing the model was given.
function SystemPromptRow({ className, text }) {
  return (
    <li className={className} role="note">
      <DetailsNote
        icon="📎"
        label="system prompt injected"
        modalTitle="System prompt"
        detail={`${text.length.toLocaleString()} characters`}
        text={text}
        copyLabel="Copy this system prompt"
      />
    </li>
  );
}

export default SystemPromptRow;
