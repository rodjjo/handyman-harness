import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, act } from '@testing-library/react';
import MessageItem from '../src/MessageItem.jsx';
import FetchCard from '../src/FetchCard.jsx';
import {
  OMISSION,
  TRUNCATION_NOTICE,
  UNTRUSTED_NOTICE,
  fetchUrlFromArguments,
  isPending,
  parseFetchResult,
  statusLabel,
  statusTone,
} from '../src/fetchCard.js';

/**
 * The **fetch card**: one `web_fetch` call in the conversation.
 *
 * The tool frames every result the same way (`Fetched <url> (HTTP <status>)`, the untrusted
 * banner, the body, and a truncation footer when anything was cut), and that framing is the
 * contract this projects. The pending state needs no result at all: a fetch call with no result
 * yet is in flight, and its target is in the call's arguments.
 */

/** The exact string the Rust formatter produces for a clean 200 (see `format.rs`). */
function framed(url, status, body, { truncated = false } = {}) {
  const footer = truncated ? `\n${TRUNCATION_NOTICE}` : '';
  return `Fetched ${url} (HTTP ${status})\n\n${UNTRUSTED_NOTICE}\n\n${body}${footer}`;
}

const CALL = { index: 0, call_id: 'c1', name: 'web_fetch', arguments: '{"url":"https://example.com/docs"}' };

describe('fetchCard — reading a framed result', () => {
  it('reads the citation, the status and the body', () => {
    const parsed = parseFetchResult(framed('https://example.com/docs', 200, '# Docs\n\nHello.'));
    expect(parsed).toEqual({
      state: 'result',
      url: 'https://example.com/docs',
      status: 200,
      truncated: false,
      omitted: false,
      body: '# Docs\n\nHello.',
    });
  });

  it('keeps a query string and a fragment in the cited URL', () => {
    const parsed = parseFetchResult(framed('https://example.com/a?x=1&y=2#frag', 200, 'body'));
    expect(parsed.url).toBe('https://example.com/a?x=1&y=2#frag');
  });

  it('reports a truncation footer and strips it from the body', () => {
    const parsed = parseFetchResult(framed('https://example.com/big', 200, 'half a page', { truncated: true }));
    expect(parsed.truncated).toBe(true);
    expect(parsed.body).toBe('half a page');
  });

  it('recognises the omission marker', () => {
    const parsed = parseFetchResult(framed('https://example.com/deep', 200, OMISSION));
    expect(parsed.omitted).toBe(true);
    expect(parsed.body).toBe(OMISSION);
    expect(parsed.truncated).toBe(false);
  });

  it('reads a non-2xx as a result, not a failure', () => {
    const parsed = parseFetchResult(framed('https://example.com/gone', 404, '404 Page Not Found'));
    expect(parsed).toMatchObject({ state: 'result', status: 404 });
    expect(parsed.body).toBe('404 Page Not Found');
  });

  it('reads a tool error as the sentence the model got', () => {
    const parsed = parseFetchResult("Error running tool 'web_fetch': destination IP is not a public address");
    expect(parsed).toEqual({ state: 'error', message: 'destination IP is not a public address' });
  });

  it('refuses to guess at anything that is not a framed fetch', () => {
    for (const text of ['', 'plain output', 'Read \'a.txt\':\n  1│hello', 'Fetched not-a-url without a status', null, undefined, 42]) {
      expect(parseFetchResult(text)).toBeNull();
    }
    // A body may legitimately contain an empty line and a header-like line without confusing it.
    const parsed = parseFetchResult(framed('https://example.com/x', 200, 'Fetched something (HTTP 999)'));
    expect(parsed.status).toBe(200);
    expect(parsed.body).toContain('Fetched something (HTTP 999)');
  });

  it('reads the requested URL out of the call arguments, tolerating junk', () => {
    expect(fetchUrlFromArguments('{"url":"https://example.com/x"}')).toBe('https://example.com/x');
    expect(fetchUrlFromArguments('{"url":"  https://example.com/x  "}')).toBe('https://example.com/x');
    expect(fetchUrlFromArguments('{}')).toBeNull();
    expect(fetchUrlFromArguments('{"url":42}')).toBeNull();
    expect(fetchUrlFromArguments('not json')).toBeNull();
    expect(fetchUrlFromArguments('')).toBeNull();
    expect(fetchUrlFromArguments(undefined)).toBeNull();
  });

  it('tones and labels the status badge', () => {
    expect(statusTone(200)).toBe('ok');
    expect(statusTone(204)).toBe('ok');
    expect(statusTone(301)).toBe('warn');
    expect(statusTone(404)).toBe('warn');
    expect(statusTone(500)).toBe('error');
    expect(statusTone(503)).toBe('error');
    expect(statusTone(NaN)).toBe('unknown');
    expect(statusLabel(200)).toBe('200 OK');
    expect(statusLabel(404)).toBe('404 Not Found');
    expect(statusLabel(500)).toBe('500 Internal Server Error');
    expect(statusLabel(599)).toBe('599', 'an unknown code shows the number, not a guess');
  });

  it('knows a call is pending when it has no result', () => {
    expect(isPending(undefined)).toBe(true);
    expect(isPending('')).toBe(false);
  });
});

describe('FetchCard — what the operator sees', () => {
  afterEach(() => cleanup());

  it('shows a spinner and the target while the fetch is in flight', () => {
    const { container } = render(<FetchCard call={CALL} content={undefined} />);
    expect(container.querySelector('.fetch-card__spinner')).not.toBeNull();
    expect(screen.getByText('https://example.com/docs')).toBeInTheDocument();
    expect(screen.getByText('fetching…')).toBeInTheDocument();
    expect(container.querySelector('.fetch-card__badge')).toBeNull();
  });

  it('shows the status badge, the final URL and the markdown that was received', () => {
    const content = framed('https://example.com/moved', 200, '# Docs\n\nHello.');
    const { container } = render(<FetchCard call={CALL} content={content} />);
    const badge = container.querySelector('.fetch-card__badge');
    expect(badge.textContent).toBe('200 OK');
    expect(badge.className).toContain('fetch-card__badge--ok');
    // The citation is where it landed, not where it was asked for.
    expect(screen.getByText('https://example.com/moved')).toBeInTheDocument();
    const fold = container.querySelector('.fetch-card__body');
    expect(fold.open).toBe(false);
    expect(fold.querySelector('summary').textContent).toContain('Markdown received');
    expect(fold.querySelector('summary').textContent).toContain('14 characters');
    expect(fold.querySelector('.fetch-card__markdown').textContent).toBe('# Docs\n\nHello.');
  });

  it('badges a missing page differently from a broken server', () => {
    const { container, rerender } = render(<FetchCard call={CALL} content={framed('https://example.com/gone', 404, 'nope')} />);
    expect(container.querySelector('.fetch-card__badge').textContent).toBe('404 Not Found');
    expect(container.querySelector('.fetch-card__badge').className).toContain('--warn');
    rerender(<FetchCard call={CALL} content={framed('https://example.com/down', 503, 'later')} />);
    expect(container.querySelector('.fetch-card__badge').textContent).toBe('503 Service Unavailable');
    expect(container.querySelector('.fetch-card__badge').className).toContain('--error');
  });

  it('flags a truncated body', () => {
    const content = framed('https://example.com/big', 200, 'the beginning', { truncated: true });
    const { container } = render(<FetchCard call={CALL} content={content} />);
    expect(container.querySelector('.fetch-card__flag').textContent).toBe('truncated');
    expect(container.querySelector('.fetch-card__markdown').textContent).toBe('the beginning');
  });

  it('flags an omitted body and says why in the tooltip', () => {
    const content = framed('https://example.com/deep', 200, OMISSION);
    const { container } = render(<FetchCard call={CALL} content={content} />);
    const flag = container.querySelector('.fetch-card__flag');
    expect(flag.textContent).toBe('omitted');
    expect(flag.getAttribute('title')).toContain('nested too deeply');
  });

  it('shows a refused fetch as a failure with the sentence', () => {
    const content = "Error running tool 'web_fetch': destination IP is not a public address";
    const { container } = render(<FetchCard call={CALL} content={content} />);
    expect(container.querySelector('.fetch-card__badge').textContent).toBe('failed');
    expect(container.querySelector('.fetch-card__error').textContent).toBe('destination IP is not a public address');
    // The target is still named — the operator wants to know what was attempted.
    expect(screen.getByText('https://example.com/docs')).toBeInTheDocument();
  });

  it('falls back to the raw text when the result is not a framed fetch', () => {
    const { container } = render(<FetchCard call={CALL} content="something else entirely" />);
    expect(container.querySelector('.fetch-card__markdown').textContent).toBe('something else entirely');
    expect(container.querySelector('.fetch-card__badge').textContent).toBe('failed');
  });
});

describe('MessageItem — a fetch batch renders as a card', () => {
  afterEach(() => cleanup());

  const results = new Map([['c1', framed('https://example.com/docs', 200, '# Docs')]]);

  it('renders the fetch card and keeps other calls in the batch line', () => {
    const item = {
      id: 'row1',
      type: 'tool_calls',
      tool_calls: [
        CALL,
        { index: 1, call_id: 'c2', name: 'bash', arguments: '{"command":"ls"}' },
      ],
    };
    const { container } = render(<MessageItem item={item} results={results} />);
    expect(container.querySelector('.fetch-card')).not.toBeNull();
    expect(container.querySelector('.fetch-card__badge').textContent).toBe('200 OK');
    // The non-fetch call keeps the ordinary batch row.
    const tools = container.querySelector('.msg--tools');
    expect(tools.textContent).toContain('bash');
    expect(tools.textContent).not.toContain('web_fetch');
  });

  it('shows the pending card for a call whose result has not arrived', () => {
    const item = { id: 'row2', type: 'tool_calls', tool_calls: [CALL] };
    const { container } = render(<MessageItem item={item} results={new Map()} />);
    expect(container.querySelector('.fetch-card__spinner')).not.toBeNull();
    expect(container.querySelector('.msg--tools')).toBeNull();
  });

  it('still offers the copy action for the batch', async () => {
    const item = { id: 'row4', type: 'tool_calls', tool_calls: [CALL] };
    const { container } = render(<MessageItem item={item} results={results} />);
    const buttons = [...container.querySelectorAll('button')];
    expect(buttons.some((button) => button.textContent.includes('copy'))).toBe(true);
    // The click writes to the clipboard through the async path, so let the update settle.
    await act(async () => {
      fireEvent.click(buttons.find((button) => button.textContent.includes('copy')));
    });
  });
});
