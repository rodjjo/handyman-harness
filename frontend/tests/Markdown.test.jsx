import { describe, it, expect, afterEach, beforeEach } from 'vitest';
import { render, cleanup } from '@testing-library/react';
import Markdown, { MARKDOWN_CACHE, MAX_CACHED_TEXT, lruByChars, markdownCacheChars } from '../src/Markdown.jsx';
import MessageList from '../src/MessageList.jsx';

/**
 * Parsed Markdown is remembered, because the same text always parses to the same tree.
 *
 * Rows are memoized, so a row is only re-parsed when *its own* text changes — but the rows are
 * still mounted again whenever the view is rebuilt: another tab of the notebook and back, another
 * session and back, a reload. Re-parsing a long conversation then costs seconds, and it is pure
 * waste. The cache is what makes those rebuilds cheap, and it is bounded (by characters, and by a
 * cap on one entry) so a session's memory stays sane.
 *
 * A prepended page is the other case the cache has to absorb: it moves every division band, so rows
 * on screen *are* re-rendered — the parse is what must not happen again. The cache's size is the
 * parse counter here: it only grows on a miss.
 */

beforeEach(() => MARKDOWN_CACHE.clear());
afterEach(() => cleanup());

describe('Markdown — the parse cache', () => {
  it('parses a text once, and re-renders it from the cache after that', () => {
    expect(MARKDOWN_CACHE.size).toBe(0);
    const first = render(<Markdown>{'# Title\n\nsome **prose**'}</Markdown>);
    expect(MARKDOWN_CACHE.size).toBe(1);
    const parsed = MARKDOWN_CACHE.get('# Title\n\nsome **prose**');
    first.unmount();

    // A fresh mount of the same text: the cache answers, and the tree is the one that was parsed.
    const second = render(<Markdown>{'# Title\n\nsome **prose**'}</Markdown>);
    expect(MARKDOWN_CACHE.get('# Title\n\nsome **prose**')).toBe(parsed);
    expect(second.container.querySelector('h1').textContent).toBe('Title');
    expect(second.container.querySelector('strong').textContent).toBe('prose');
    expect(MARKDOWN_CACHE.size).toBe(1);
  });

  it('does not remember a body over the single-entry cap', () => {
    const huge = 'x'.repeat(MAX_CACHED_TEXT + 1);
    const { container } = render(<Markdown>{huge}</Markdown>);
    expect(container.textContent).toContain('xxx');
    expect(MARKDOWN_CACHE.has(huge)).toBe(false);

    const small = 'y'.repeat(MAX_CACHED_TEXT);
    render(<Markdown>{small}</Markdown>);
    expect(MARKDOWN_CACHE.has(small)).toBe(true);
  });

});

describe('lruByChars — the cache bound', () => {
  // Eight 1 KiB entries in a 4 KiB cache, so eviction is about the bookkeeping and not about
  // parsing megabytes of markdown to get there.
  const entry = (n) => `e${n}`.padEnd(1024, 'x');
  const budget = 4 * 1024;

  it('evicts the least recently used entry once the character budget is spent', () => {
    const cache = lruByChars(budget);
    for (let i = 0; i < 6; i += 1) cache.set(entry(i), i);
    expect(cache.chars()).toBeLessThanOrEqual(budget);
    expect(cache.size).toBeLessThanOrEqual(4);
    expect(cache.has(entry(0))).toBe(false);
    expect(cache.get(entry(5))).toBe(5);
  });

  it('keeps what is read, and re-reading does not grow the cache', () => {
    const cache = lruByChars(budget);
    cache.set(entry(0), 0);
    cache.set(entry(1), 1);
    expect(cache.get(entry(0))).toBe(0);
    // A read makes `e0` the most recently used, so `e1` is what goes next.
    cache.set(entry(2), 2);
    cache.set(entry(3), 3);
    cache.set(entry(4), 4);
    expect(cache.has(entry(0))).toBe(true);
    expect(cache.has(entry(1))).toBe(false);
    const before = cache.size;
    cache.set(entry(4), 4);
    expect(cache.size).toBe(before);
  });

  it('keeps a single entry that is bigger than the whole budget (it is the newest)', () => {
    const cache = lruByChars(1024);
    cache.set(entry(9), 9);
    expect(cache.get(entry(9))).toBe(9);
    expect(cache.size).toBe(1);
  });
});

describe('Markdown — a rebuild of the conversation', () => {
  const rows = [];
  for (let i = 0; i < 40; i += 1) {
    rows.push({ id: `u${i}`, type: 'user', text: `question ${i}` });
    rows.push({ id: `c${i}`, type: 'content', text: `answer ${i}` });
  }

  it('parses each row once on mount, and nothing again on a rebuild that only re-renders', () => {
    const first = render(<MessageList items={rows} conversationId="s1" />);
    const parsed = MARKDOWN_CACHE.size;
    expect(parsed).toBe(rows.length);
    first.unmount();

    // The same conversation drawn again (a tab switch, a session switch): every row is mounted
    // afresh, and every one of them is answered from the cache.
    const again = render(<MessageList items={rows} conversationId="s1" />);
    expect(MARKDOWN_CACHE.size).toBe(parsed);
    expect(again.container.textContent).toContain('answer 39');
  });

  it('parses the rows a prepended page brings, and no others', () => {
    const { rerender } = render(<MessageList items={rows} conversationId="s1" hasMore onLoadOlder={() => {}} />);
    const parsed = MARKDOWN_CACHE.size;

    const page = [
      { id: 'u-old', type: 'user', text: 'an older question' },
      { id: 'c-old', type: 'content', text: 'an older answer' },
    ];
    rerender(<MessageList items={[...page, ...rows]} conversationId="s1" hasMore onLoadOlder={() => {}} />);
    expect(MARKDOWN_CACHE.size - parsed).toBe(2);
  });
});
