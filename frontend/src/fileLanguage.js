// The **language** of a file, from its name: what the Files tab hands the syntax highlighter.
//
// A viewer has one signal for "how should this read?" — the extension (and, for the handful of
// extension-less names that mean something, the file name itself). Anything unrecognised is
// `null`, and the viewer renders it as plain text rather than guessing: a wrong grammar is worse
// than no grammar.
//
// Pure, tested directly in `tests/Files.test.jsx`.

/// The file name's extension, lower-cased, without the dot (`""` when there is none).
export function extensionOf(path) {
  const name = String(path ?? '').split('/').pop() ?? '';
  const dot = name.lastIndexOf('.');
  // A leading dot is a hidden file's name, not an extension (`.gitignore` has no extension).
  if (dot <= 0) return '';
  return name.slice(dot + 1).toLowerCase();
}

/// The base name of a path.
export function baseNameOf(path) {
  return String(path ?? '').split('/').pop() ?? '';
}

/// Names that carry a language without an extension.
const BY_NAME = {
  dockerfile: 'docker',
  makefile: 'makefile',
  gemfile: 'ruby',
  rakefile: 'ruby',
  'cmakelists.txt': 'cmake',
  '.gitignore': 'git',
  '.gitattributes': 'git',
};

/// Extensions that map to a Prism language this viewer registers.
const BY_EXTENSION = {
  rs: 'rust',
  c: 'c',
  h: 'c',
  cpp: 'cpp',
  cxx: 'cpp',
  cc: 'cpp',
  hpp: 'cpp',
  hh: 'cpp',
  hxx: 'cpp',
  py: 'python',
  pyi: 'python',
  js: 'javascript',
  mjs: 'javascript',
  cjs: 'javascript',
  jsx: 'jsx',
  ts: 'typescript',
  tsx: 'tsx',
  json: 'json',
  jsonc: 'json',
  yaml: 'yaml',
  yml: 'yaml',
  toml: 'toml',
  ini: 'ini',
  cfg: 'ini',
  conf: 'ini',
  sh: 'bash',
  bash: 'bash',
  zsh: 'bash',
  go: 'go',
  java: 'java',
  kt: 'kotlin',
  rb: 'ruby',
  php: 'php',
  cs: 'csharp',
  swift: 'swift',
  lua: 'lua',
  sql: 'sql',
  html: 'markup',
  htm: 'markup',
  xml: 'markup',
  svg: 'markup',
  css: 'css',
  scss: 'scss',
  less: 'less',
  md: 'markdown',
  markdown: 'markdown',
  diff: 'diff',
  patch: 'diff',
  dockerignore: 'git',
};

/**
 * The syntax highlighter's language for a file, or `null` for plain text.
 *
 * `null` is a real answer — the viewer renders no highlighting rather than a wrong one — so a
 * `.txt`, a `.log`, a binary name and an extension-less file all read as text.
 */
export function languageOf(path) {
  const name = baseNameOf(path).toLowerCase();
  if (BY_NAME[name]) return BY_NAME[name];
  const extension = extensionOf(name);
  return BY_EXTENSION[extension] ?? null;
}
