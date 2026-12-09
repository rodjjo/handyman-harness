import { instructionSources } from '../rows.js';
import { DetailsNote } from './Notes.jsx';

/// The `instructions` row: the workspace-instruction frame (`AGENTS.md` and its siblings, plus the
/// set/update/remove deltas). The row *mentions* the injection and names the files; the button
/// opens the frame the model actually read, which is the rules the agent is running under.
function InstructionsRow({ className, text }) {
  const sources = instructionSources(text);
  return (
    <li className={className} role="note">
      <DetailsNote
        icon="📎"
        label="workspace instructions injected"
        modalTitle="Workspace instructions"
        detail={sources.length > 0 ? sources.join(', ') : 'into context'}
        text={text}
        copyLabel="Copy these workspace instructions"
      />
    </li>
  );
}

export default InstructionsRow;
