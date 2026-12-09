// The **fetch card**: one `web_fetch` call, as a card in the conversation.
//
// The spec's §1.1 asks the browser to show a fetch while it is in flight and after it lands —
// the final URL, the HTTP status, and whether the text was cut or replaced. A tool call and its
// result already stream to the browser as rows, so this is a *presentation* of those rows rather
// than a second data channel: the target URL comes from the call's arguments, the rest from the
// framed result (`fetchCard.js` parses it).
//
// It deliberately shows the Markdown the model received, folded: "what did the agent actually
// read?" is the question an operator has when a fetched page says something surprising.

import {
  fetchUrlFromArguments,
  isPending,
  parseFetchResult,
  statusLabel,
  statusTone,
} from './fetchCard.js';
import { useFoldRail } from './FoldRail.jsx';

/// The card's own body fold: a `<details>` whose summary is passed as its first child, with the
/// click-to-fold rail between the summary and the content.
function MarkdownFold({ label, children }) {
  const fold = useFoldRail(label);
  const [summary, ...body] = children;
  return (
    <details className="fetch-card__body foldable" onToggle={fold.onToggle}>
      {summary}
      {fold.rail}
      {body}
    </details>
  );
}

export default function FetchCard({ call, content }) {
  const pending = isPending(content);
  const parsed = pending ? null : parseFetchResult(content);
  // The target the call named; once it landed, where it actually answered (a same-origin
  // redirect changes the path, and the citation is the one the model was given).
  const requestedUrl = fetchUrlFromArguments(call?.arguments);
  const url = parsed?.url ?? requestedUrl ?? '';

  return (
    <article className="fetch-card" aria-label="Web fetch">
      <header className="fetch-card__head">
        {pending ? (
          <span className="fetch-card__spinner" aria-hidden="true" />
        ) : parsed?.state === 'result' ? (
          <span className={`fetch-card__badge fetch-card__badge--${statusTone(parsed.status)}`}>
            {statusLabel(parsed.status)}
          </span>
        ) : (
          <span className="fetch-card__badge fetch-card__badge--error">failed</span>
        )}
        <code className="fetch-card__url" title={url}>
          {url || 'unknown URL'}
        </code>
        {pending && <span className="fetch-card__note">fetching…</span>}
        {parsed?.truncated && (
          <span className="fetch-card__flag" title="The body hit a byte, character or output cap.">
            truncated
          </span>
        )}
        {parsed?.omitted && (
          <span
            className="fetch-card__flag"
            title="The markup nested too deeply to convert safely, so the body was omitted."
          >
            omitted
          </span>
        )}
      </header>

      {parsed?.state === 'error' && <p className="fetch-card__error">{parsed.message}</p>}

      {parsed?.state === 'result' && parsed.body && (
        <MarkdownFold label="Collapse the fetched markdown">
          <summary className="fetch-card__summary">
            Markdown received{parsed.omitted ? '' : ` · ${parsed.body.length.toLocaleString()} characters`}
          </summary>
          <pre className="fetch-card__markdown">{parsed.body}</pre>
        </MarkdownFold>
      )}

      {/* Not a framed fetch result (an older backend, or a shape this parser does not know):
          show the raw text rather than losing it. */}
      {!pending && !parsed && content !== undefined && (
        <MarkdownFold label="Collapse the result">
          <summary className="fetch-card__summary">Result</summary>
          <pre className="fetch-card__markdown">{content}</pre>
        </MarkdownFold>
      )}
    </article>
  );
}
