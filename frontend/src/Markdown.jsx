// Renders a message body as Markdown.
//
// Models reply in Markdown almost always, so a raw-text conversation reads as a wall
// of `**`, `##` and backticks. This wraps `react-markdown` (plus GFM for tables,
// strikethrough and autolinks) with the options every prose surface shares.
//
// It deliberately does **not** enable raw HTML (`rehype-raw`): model output stays
// inert text, so a reply can never inject markup into the page.
//
// Only the prose surfaces use it — user turns, assistant content, and the thinking
// block. Tool calls/results and the error/stopped labels stay plain, because their
// bodies are JSON, command output and identifiers, not prose.
//
// ## Why the parsed result is remembered
//
// Parsing is the expensive half of drawing a conversation: the component below walks the
// text with remark-gfm and builds a tree, and a long session has hundreds of prose rows.
// Row-level memoization means a row is only re-parsed when *its own* text changes (see
// `areRowPropsEqual` in `MessageItem.jsx`), but the rows are still **mounted** again every
// time the view is built from scratch — switching to another tab of the notebook and back,
// opening another session and returning, a reload. Re-parsing the whole conversation then
// costs seconds and is pure waste: the same text always parses to the same tree.
//
// So the element this component produced for a piece of text is remembered, keyed by the
// exact text, in a bounded cache. React elements are immutable descriptors, so reusing one
// is safe — it is the tree the parser would have produced. The bound is on **characters**
// rather than entries, because one entry can be a whole file dump; eviction is
// least-recently-used, and a text longer than `MAX_CACHED_TEXT` is not remembered at all (one
// huge body is not what makes a re-mount slow, and it would evict everything else).

import { memo } from 'react';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';

// Stable plugin array: a fresh array each render would make react-markdown re-parse.
const REMARK_PLUGINS = [remarkGfm];

/// The parsed-markdown cache: `text -> React element`, bounded by `MARKDOWN_CACHE_CHARS`.
export const MARKDOWN_CACHE_CHARS = 2 * 1024 * 1024;

/// Prose longer than this is parsed but not remembered (see the module comment).
export const MAX_CACHED_TEXT = 32 * 1024;

/// A **least-recently-used cache bounded by the characters of its keys**.
///
/// The bound cannot be a number of entries: one entry can be a whole file dump, so a hundred
/// entries could be a hundred megabytes and a thousand small ones would evict the prose the
/// conversation actually shows. Characters are what the memory tracks, and reading an entry marks
/// it as the most recently used one, so what is on screen survives what scrolled away.
export function lruByChars(budget) {
  const entries = new Map();
  const chars = () => {
    let total = 0;
    for (const key of entries.keys()) total += key.length;
    return total;
  };
  return {
    has: (key) => entries.has(key),
    get size() {
      return entries.size;
    },
    chars,
    clear: () => entries.clear(),
    get(key) {
      if (!entries.has(key)) return undefined;
      const value = entries.get(key);
      // Re-insert, so insertion order keeps meaning "least recently used first".
      entries.delete(key);
      entries.set(key, value);
      return value;
    },
    set(key, value) {
      if (entries.has(key)) entries.delete(key);
      entries.set(key, value);
      let total = chars();
      for (const oldest of entries.keys()) {
        if (total <= budget) break;
        // The entry just written is the newest, so it is only reached when it alone overflows.
        if (oldest === key) continue;
        entries.delete(oldest);
        total -= oldest.length;
      }
    },
  };
}

/// What the parsed markdown is remembered in. Exported so tests can drive it.
export const MARKDOWN_CACHE = lruByChars(MARKDOWN_CACHE_CHARS);

/// The characters the cache currently holds.
export function markdownCacheChars() {
  return MARKDOWN_CACHE.chars();
}

function parse(text) {
  return (
    <ReactMarkdown
      remarkPlugins={REMARK_PLUGINS}
      // Drop the AST `node` prop before spreading onto the DOM, and open links
      // away from the app (they cannot reach back into it).
      components={{ a: ({ node: _node, ...rest }) => <a {...rest} target="_blank" rel="noreferrer noopener" /> }}
    >
      {text}
    </ReactMarkdown>
  );
}

/// The parsed element for `text`, from the cache when it is already there.
function parsed(text) {
  const hit = MARKDOWN_CACHE.get(text);
  if (hit !== undefined) return hit;
  const element = parse(text);
  if (text.length <= MAX_CACHED_TEXT) MARKDOWN_CACHE.set(text, element);
  return element;
}

// Memoized like the rows: a re-render that carries the same text must not parse it again.
function Markdown({ children }) {
  return <div className="msg__md">{parsed(children || '')}</div>;
}

export default memo(Markdown);
