import FetchCard from '../FetchCard.jsx';
import { ToolActivity } from './ToolActivity.jsx';
import { TurnActions } from './TurnActions.jsx';

/// The registered name of the web-fetch tool: its calls get a card instead of a line.
const FETCH_TOOL_NAME = 'web_fetch';

// What the copy button of a tool-call item puts on the clipboard: one
// `name arguments` line per call, which is what a reader would paste elsewhere. One item is one
// call (`conversationRows` splits a batch), so this is one line in practice; the plural shape is
// kept for the renderer's own fallback and is what a multi-call row would write.
export function toolCallsText(tool_calls) {
  return (tool_calls || [])
    .map((call) => `${call.name || '(unnamed)'} ${call.arguments || '{}'}`)
    .join('\n');
}

/// The `tool_calls` row: a fetch reads as a card, every other call keeps the batch line with the
/// arguments and the output folded underneath, and the copy affordance writes one line per call.
function ToolCallsRow({ className, toolCalls, results, toolDiffs, sessionId }) {
  const calls = toolCalls ?? [];
  // A fetch reads as a card (final URL, status, what it actually received); every other call
  // keeps the batch line, with the arguments and the output folded underneath. A `read_image`
  // is one of those — its name, its arguments and the block it returned stay put, and the
  // picture the block names is added under them.
  const contentOf = (call) => (results && call.call_id ? results.get(call.call_id) : undefined);
  const fetches = calls.filter((call) => call.name === FETCH_TOOL_NAME);
  const others = calls.filter((call) => call.name !== FETCH_TOOL_NAME);
  return (
    <li className={className}>
      {fetches.map((call) => (
        <FetchCard key={call.call_id || call.index} call={call} content={contentOf(call)} />
      ))}
      {others.length > 0 && (
        <ToolActivity tool_calls={others} results={results} toolDiffs={toolDiffs} sessionId={sessionId} />
      )}
      {calls.length > 0 && (
        <TurnActions
          text={toolCallsText(calls)}
          label={calls.length === 1 ? 'Copy this tool call' : 'Copy these tool calls'}
        />
      )}
    </li>
  );
}

export default ToolCallsRow;
