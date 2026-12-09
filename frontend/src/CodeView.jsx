// The **CodeView**: one file's text, highlighted.
//
// The Files tab is read-only, so this is a *view*: nothing here is editable, and the highlight is
// presentation only. The languages are registered explicitly (Prism's light build) rather than
// pulling every grammar in — a project browser that carries the whole of Prism for the sake of a
// viewer would pay for it in the embedded bundle — and an unregistered language falls back to plain
// text, which is what `languageOf` returns for anything it does not know.
//
// The colours are the app's own CSS variables (`--code-keyword`, `--code-string`, …): the style
// object below maps Prism's token classes onto them, so the highlighting follows the dark/light
// theme with the rest of the interface instead of pinning a second palette inside the code pane.
// The size comes from a variable too (`--code-font-size`), which is how the file dialog sets the
// same text a size up from the pane without this component knowing where it is being drawn.
//
// A long line either scrolls or **wraps**, and which one is the caller's call (`wrap`). The pane
// scrolls, because a narrow column that re-flowed source code would be harder to read than one an
// operator can push sideways; the dialog wraps, because a dialog is the place a line is meant to be
// read whole and a horizontal scrollbar across the bottom of a window is not (see `FileModal.jsx`).
// Wrapping is `white-space: pre-wrap` — the file's own line breaks and indentation are kept, and a
// break is added only where a line would run past the edge — plus `overflow-wrap: anywhere`, so a
// single unbroken run of text (a base64 blob, a long URL, a minified line) breaks rather than
// forcing the sideways scroll this is here to avoid.

import { PrismLight as SyntaxHighlighter } from 'react-syntax-highlighter';
import bash from 'react-syntax-highlighter/dist/esm/languages/prism/bash';
import c from 'react-syntax-highlighter/dist/esm/languages/prism/c';
import cmake from 'react-syntax-highlighter/dist/esm/languages/prism/cmake';
import cpp from 'react-syntax-highlighter/dist/esm/languages/prism/cpp';
import csharp from 'react-syntax-highlighter/dist/esm/languages/prism/csharp';
import css from 'react-syntax-highlighter/dist/esm/languages/prism/css';
import diff from 'react-syntax-highlighter/dist/esm/languages/prism/diff';
import docker from 'react-syntax-highlighter/dist/esm/languages/prism/docker';
import git from 'react-syntax-highlighter/dist/esm/languages/prism/git';
import go from 'react-syntax-highlighter/dist/esm/languages/prism/go';
import ini from 'react-syntax-highlighter/dist/esm/languages/prism/ini';
import java from 'react-syntax-highlighter/dist/esm/languages/prism/java';
import javascript from 'react-syntax-highlighter/dist/esm/languages/prism/javascript';
import json from 'react-syntax-highlighter/dist/esm/languages/prism/json';
import jsx from 'react-syntax-highlighter/dist/esm/languages/prism/jsx';
import kotlin from 'react-syntax-highlighter/dist/esm/languages/prism/kotlin';
import less from 'react-syntax-highlighter/dist/esm/languages/prism/less';
import lua from 'react-syntax-highlighter/dist/esm/languages/prism/lua';
import makefile from 'react-syntax-highlighter/dist/esm/languages/prism/makefile';
import markdown from 'react-syntax-highlighter/dist/esm/languages/prism/markdown';
import markup from 'react-syntax-highlighter/dist/esm/languages/prism/markup';
import php from 'react-syntax-highlighter/dist/esm/languages/prism/php';
import python from 'react-syntax-highlighter/dist/esm/languages/prism/python';
import ruby from 'react-syntax-highlighter/dist/esm/languages/prism/ruby';
import rust from 'react-syntax-highlighter/dist/esm/languages/prism/rust';
import scss from 'react-syntax-highlighter/dist/esm/languages/prism/scss';
import sql from 'react-syntax-highlighter/dist/esm/languages/prism/sql';
import swift from 'react-syntax-highlighter/dist/esm/languages/prism/swift';
import toml from 'react-syntax-highlighter/dist/esm/languages/prism/toml';
import tsx from 'react-syntax-highlighter/dist/esm/languages/prism/tsx';
import typescript from 'react-syntax-highlighter/dist/esm/languages/prism/typescript';
import yaml from 'react-syntax-highlighter/dist/esm/languages/prism/yaml';

// Registration order matters where one grammar extends another: `cpp` is built on `c`, `jsx` on
// `markup` + `javascript`, `tsx` on `jsx` + `typescript`.
const LANGUAGES = {
  markup, css, javascript, jsx, typescript, tsx, json, yaml, toml, ini, bash, git, diff,
  c, cpp, rust, python, go, java, kotlin, ruby, php, csharp, swift, lua, sql, markdown,
  scss, less, docker, makefile, cmake,
};

for (const [name, grammar] of Object.entries(LANGUAGES)) {
  SyntaxHighlighter.registerLanguage(name, grammar);
}

/// The Prism token classes, mapped onto the app's code palette.
const CODE_STYLE = {
  'code[class*="language-"]': {
    color: 'var(--code-text)',
    background: 'none',
    fontFamily: 'ui-monospace, SFMono-Regular, Menlo, monospace',
    fontSize: 'var(--code-font-size, 0.76rem)',
    lineHeight: 1.5,
    whiteSpace: 'pre',
    tabSize: 4,
  },
  'pre[class*="language-"]': {
    color: 'var(--code-text)',
    background: 'none',
    margin: 0,
    padding: 0,
    fontFamily: 'ui-monospace, SFMono-Regular, Menlo, monospace',
    fontSize: 'var(--code-font-size, 0.76rem)',
    lineHeight: 1.5,
    whiteSpace: 'pre',
    tabSize: 4,
  },
  comment: { color: 'var(--code-comment)', fontStyle: 'italic' },
  prolog: { color: 'var(--code-comment)' },
  doctype: { color: 'var(--code-comment)' },
  cdata: { color: 'var(--code-comment)' },
  punctuation: { color: 'var(--code-punctuation)' },
  property: { color: 'var(--code-name)' },
  tag: { color: 'var(--code-keyword)' },
  boolean: { color: 'var(--code-number)' },
  number: { color: 'var(--code-number)' },
  constant: { color: 'var(--code-number)' },
  symbol: { color: 'var(--code-number)' },
  deleted: { color: 'var(--code-deleted)' },
  selector: { color: 'var(--code-string)' },
  'attr-name': { color: 'var(--code-name)' },
  string: { color: 'var(--code-string)' },
  char: { color: 'var(--code-string)' },
  builtin: { color: 'var(--code-builtin)' },
  inserted: { color: 'var(--code-inserted)' },
  operator: { color: 'var(--code-punctuation)' },
  entity: { color: 'var(--code-name)' },
  url: { color: 'var(--code-string)' },
  atrule: { color: 'var(--code-keyword)' },
  'attr-value': { color: 'var(--code-string)' },
  keyword: { color: 'var(--code-keyword)' },
  function: { color: 'var(--code-function)' },
  'class-name': { color: 'var(--code-type)' },
  regex: { color: 'var(--code-string)' },
  important: { color: 'var(--code-keyword)', fontWeight: 'bold' },
  variable: { color: 'var(--code-text)' },
  namespace: { color: 'var(--code-type)' },
  'maybe-class-name': { color: 'var(--code-type)' },
  parameter: { color: 'var(--code-text)' },
  'template-string': { color: 'var(--code-string)' },
  'interpolation-punctuation': { color: 'var(--code-keyword)' },
};

/// The same palette and the same size, with the one property that differs between the two
/// viewers: a long line wraps instead of running past the edge.
const WRAP_STYLE = {
  ...CODE_STYLE,
  'code[class*="language-"]': {
    ...CODE_STYLE['code[class*="language-"]'],
    whiteSpace: 'pre-wrap',
    overflowWrap: 'anywhere',
  },
  'pre[class*="language-"]': {
    ...CODE_STYLE['pre[class*="language-"]'],
    whiteSpace: 'pre-wrap',
    overflowWrap: 'anywhere',
  },
};

export default function CodeView({ text, language, wrap = false }) {
  return (
    <SyntaxHighlighter
      language={language ?? 'text'}
      style={wrap ? WRAP_STYLE : CODE_STYLE}
      // A long file is the pane's problem, not the page's: the viewer scrolls, unless `wrap` asked
      // for the dialog's behaviour. The style object carries the `white-space` either way — the
      // library's own `wrapLongLines` writes `pre` *over* the style object's `pre-wrap`, so it
      // cannot express this, and it would also turn every line into its own element.
      wrapLongLines={false}
      PreTag="div"
      data-testid="code-view"
    >
      {text ?? ''}
    </SyntaxHighlighter>
  );
}
