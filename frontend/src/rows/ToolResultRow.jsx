import ReadImagePreview from '../ReadImagePreview.jsx';
import { useFoldRail } from '../FoldRail.jsx';
import { Caret } from './Caret.jsx';
import ToolBody from './ToolBody.jsx';
import { TurnActions } from './TurnActions.jsx';

function ToolResult({ call_id, content, sessionId }) {
  const fold = useFoldRail('Collapse tool result');
  return (
    <details className="msg__tools msg--result foldable" role="note" onToggle={fold.onToggle}>
      <summary className="msg__summary">
        <Caret />
        <span className="msg__summary-label">Result — {call_id || 'tool'}</span>
      </summary>
      {fold.rail}
      <ToolBody content={content} label="Tool result" />
      <ReadImagePreview content={content} sessionId={sessionId} />
    </details>
  );
}

/// The `tool_result` row: a result whose call row is gone (compacted away, or restored from an
/// older shape) still shows the picture it read, inside the fold that holds its text, plus the
/// copy affordance for the output.
function ToolResultRow({ className, callId, content, sessionId }) {
  return (
    <li className={className}>
      {/* A result whose call row is gone (compacted away, or restored from an older shape)
          still shows the picture it read, inside the fold that holds its text. */}
      <ToolResult call_id={callId} content={content} sessionId={sessionId} />
      <TurnActions text={content} label="Copy this tool result" />
    </li>
  );
}

export default ToolResultRow;
