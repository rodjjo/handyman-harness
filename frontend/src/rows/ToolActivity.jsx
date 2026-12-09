import DiffCard, { intendedDiffs } from '../DiffCard.jsx';
import ReadImagePreview from '../ReadImagePreview.jsx';
import { useFoldRail } from '../FoldRail.jsx';
import { resultFailed, scheduledJob } from '../rows.js';
import { Caret } from './Caret.jsx';
import ToolBody from './ToolBody.jsx';

/// The outcome of one call, from the result content folded into the row: `ok`, `error`,
/// `running` (no result yet) or `scheduled` (the call started a background job).
function callOutcome(call, results) {
  const content = results && call.call_id ? results.get(call.call_id) : undefined;
  if (content === undefined) return 'running';
  if (resultFailed(content)) return 'error';
  if (scheduledJob(content)) return 'scheduled';
  return 'ok';
}

const OUTCOME_LABEL = { ok: 'ok', error: 'error', running: 'running…', scheduled: 'scheduled' };

/// The MCP server a bridged tool call came from, when it is one.
///
/// A bridged tool's public name is `mcp__<serverName>__<toolName>`, so the origin is already in
/// the name; the badge just makes it visible at a glance, which is what an operator needs when
/// several servers contribute tools.
function mcpServerOf(name) {
  if (typeof name !== 'string' || !name.startsWith('mcp__')) return null;
  const rest = name.slice('mcp__'.length);
  const at = rest.indexOf('__');
  return at > 0 ? rest.slice(0, at) : null;
}

/// The origin tag beside a tool name (`null` for the harness's own tools).
function McpTag({ name }) {
  const server = mcpServerOf(name);
  if (!server) return null;
  return (
    <span className="msg__mcp-tag" title={`Bridged from the '${server}' MCP server`}>
      mcp:{server}
    </span>
  );
}

// Every tool call is a collapsed row of its own (`ToolActivity` below): the summary names the call
// and its outcome (`read → ok`), and the fold holds the arguments and the output it produced, so
// "what did it do?" is one click away. A message that asks for several tools at once is split into
// that many items before this runs (see `conversationRows`), which is what gives each call its own
// hover region and its own copy button; `ToolActivity` still draws a whole batch, so a row that
// reaches it with several calls stays readable.
export function ToolActivity({ tool_calls, results, toolDiffs, sessionId }) {
  // The hook comes first: an early return above it would make the hook count depend on the props.
  const fold = useFoldRail('Collapse tool calls');
  if (!tool_calls || tool_calls.length === 0) return null;
  const outcomes = tool_calls.map((call) => callOutcome(call, results));
  const failed = outcomes.some((outcome) => outcome === 'error');
  return (
    <details className={`msg__tools msg--tools foldable${failed ? ' msg--tools-failed' : ''}`} onToggle={fold.onToggle}>
      <summary className="msg__summary">
        <Caret />
        <span className="msg__summary-label">
          {tool_calls.map((call, i) => (
            <span key={call.call_id || call.index} className="msg__tool-outcome">
              {i > 0 ? ', ' : ''}
              <code className="msg__tool">{call.name || '(unnamed)'}</code>
              <McpTag name={call.name} />
              <span className={`msg__outcome msg__outcome--${outcomes[i]}`}> → {OUTCOME_LABEL[outcomes[i]]}</span>
            </span>
          ))}
        </span>
      </summary>
      {fold.rail}
      <ul className="msg__list">
        {tool_calls.map((call) => {
          const content = results && call.call_id ? results.get(call.call_id) : undefined;
          // A file mutation shows the lines it changed: the hunks the tool applied (its result
          // metadata), or — before the result lands — the change the arguments ask for. Everything
          // else keeps its raw arguments, which is the shape a reader audits.
          const diffs = (toolDiffs && call.call_id && toolDiffs.get(call.call_id)) || intendedDiffs(call);
          return (
            <li key={call.call_id || call.index}>
              <code className="msg__tool">{call.name || '(unnamed)'}</code>
              <McpTag name={call.name} />
              {diffs ? <DiffCard diffs={diffs} /> : <ToolBody content={call.arguments || '{}'} label="Arguments" lineClassName="msg__args" />}
              {/* An image read keeps its name, its arguments and the block it returned; the
                  picture the block named is added under them (see `ReadImagePreview`). */}
              <ReadImagePreview call={call} content={content} sessionId={sessionId} />
              {content !== undefined && <ToolBody content={content} label="Tool result" />}
            </li>
          );
        })}
      </ul>
    </details>
  );
}
