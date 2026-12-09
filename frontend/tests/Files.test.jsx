import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor, within } from '@testing-library/react';
import FilesPanel from '../src/FilesPanel.jsx';
import Notebook from '../src/Notebook.jsx';
import { HarnessClient } from '../src/client.js';
import { extensionOf, languageOf } from '../src/fileLanguage.js';
import VolumeControl, { DEFAULT_VOLUME, VOLUME_KEY, readVolume } from '../src/VolumeControl.jsx';

/**
 * The **Files** tab: the current session's workspace, as a tree with a read-only viewer.
 *
 * The two halves are the point — a tree of the project (directories first, alphabetically, loaded a
 * directory at a time) and the file clicked in it, highlighted and uneditable. With no session
 * selected there is no project, and the tab says so instead of failing.
 */

const noopWebSocket = () => ({
  onopen: null, onclose: null, onerror: null, onmessage: null,
  send() {}, close() {}, addEventListener() {}, removeEventListener() {},
});

afterEach(() => {
  cleanup();
  // The volume is a *browser* preference: it survives the test that set it unless it is cleared.
  localStorage.removeItem(VOLUME_KEY);
});

const dir = (name, path) => ({ name, path, kind: 'directory' });
const file = (name, path) => ({ name, path, kind: 'file' });

/// A fake client whose tree and files are looked up by the exact path asked for.
function fakeClient({ tree = {}, files = {}, sessionId = 's1', containers = true, fullAccess = false } = {}) {
  return {
    sessionId,
    // `useStore` subscribes so a client change re-renders: the panel is a subscriber like every
    // other surface.
    subscribe: () => () => {},
    listProject: vi.fn(async (id, path) => tree[path] ?? { path, entries: [], error: tree[`${path}:error`] }),
    readProjectFile: vi.fn(async (id, path) => files[path] ?? { kind: 'error', path, error: 'not found' }),
    // The notebook asks the client whether the session's workspace runs containers, and offers the tab
    // only when it does; the machines tab is gated on the full-access mode, which this fake leaves off
    // unless a test asks for it. The real client derives both from the workspace record the sidebar
    // holds (`fullAccessForSession`, `containersEnabledForSession`).
    containersEnabledForSession: () => containers,
    fullAccessForSession: () => fullAccess,
  };
}

function renderPanel(client, props = {}) {
  return render(<FilesPanel client={client} sessionId="s1" {...props} />);
}

describe('fileLanguage — the language of a file', () => {
  it('reads the extension, and knows the names that carry their own language', () => {
    expect(languageOf('src/main.rs')).toBe('rust');
    expect(languageOf('app/views.py')).toBe('python');
    expect(languageOf('engine/core.cpp')).toBe('cpp');
    expect(languageOf('engine/core.c')).toBe('c');
    expect(languageOf('web/app.tsx')).toBe('tsx');
    expect(languageOf('Cargo.toml')).toBe('toml');
    expect(languageOf('ci/workflow.yml')).toBe('yaml');
    expect(languageOf('Dockerfile')).toBe('docker');
    expect(languageOf('Makefile')).toBe('makefile');
    expect(languageOf('.gitignore')).toBe('git');
    // Case is not a language.
    expect(languageOf('SRC/MAIN.RS')).toBe('rust');
  });

  it('answers null for anything it does not know', () => {
    // A wrong grammar is worse than none: unknown extensions, plain text, a hidden file's name and
    // an extension-less file all render as text.
    expect(languageOf('notes.txt')).toBeNull();
    expect(languageOf('build.log')).toBeNull();
    expect(languageOf('LICENSE')).toBeNull();
    expect(languageOf('.env')).toBeNull();
    expect(languageOf('')).toBeNull();
    expect(extensionOf('.gitignore')).toBe('', 'a leading dot is a name, not an extension');
    expect(extensionOf('a/b/c.tar.gz')).toBe('gz');
  });
});

describe('HarnessClient — the project endpoints', () => {
  it('listProject reads one directory, and reports an in-band error as one', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url) => {
        calls.push(url);
        return { ok: true, json: async () => ({ status: 'ok', path: 'src', entries: [file('main.rs', 'src/main.rs')] }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    const result = await client.listProject('s1', 'src');
    expect(calls[0]).toBe('/api/sessions/s1/tree?path=src');
    expect(result).toEqual({ path: 'src', entries: [file('main.rs', 'src/main.rs')] });

    const failing = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => ({ status: 'error', error: 'the path must stay inside the workspace' }) }),
      WebSocketImpl: noopWebSocket,
    });
    expect(await failing.listProject('s1', '../x')).toEqual({
      path: '../x',
      entries: [],
      error: 'the path must stay inside the workspace',
    });
  });

  it('readProjectFile reads one file, and passes its kind through', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url) => {
        calls.push(url);
        return { ok: true, json: async () => ({ status: 'ok', kind: 'text', path: 'a.txt', content: 'hi', truncated: false, bytes: 2 }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    const result = await client.readProjectFile('s1', 'a b.txt');
    expect(calls[0]).toBe('/api/sessions/s1/text?path=a%20b.txt');
    expect(result).toMatchObject({ kind: 'text', content: 'hi', bytes: 2 });
  });
});

describe('FilesPanel — the project tree', () => {
  it('is empty when no session is selected, and asks for nothing', () => {
    const client = fakeClient();
    render(<FilesPanel client={client} sessionId="" />);
    expect(screen.getByText('Select a session to browse its workspace files.')).toBeInTheDocument();
    expect(client.listProject).not.toHaveBeenCalled();
  });

  it('lists directories first, then files, and opens a directory on click', async () => {
    const client = fakeClient({
      tree: {
        '': { path: '', entries: [dir('src', 'src'), dir('docs', 'docs'), file('Cargo.toml', 'Cargo.toml'), file('README.md', 'README.md')] },
        src: { path: 'src', entries: [file('main.rs', 'src/main.rs')] },
      },
    });
    const { container } = renderPanel(client);

    await screen.findByText('src');
    const names = [...container.querySelectorAll('.files__list .files__name')].map((node) => node.textContent);
    expect(names).toEqual(['src', 'docs', 'Cargo.toml', 'README.md'], 'directories first, then files, alphabetically');

    // A directory is loaded when it is first opened — and only then.
    expect(client.listProject).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole('button', { name: /^src/ }));
    await screen.findByText('main.rs');
    expect(client.listProject).toHaveBeenCalledWith('s1', 'src');
    // Opening it again re-reads nothing (the listing is kept), and closing hides it.
    fireEvent.click(screen.getByRole('button', { name: /^src/ }));
    expect(screen.queryByText('main.rs')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: /^src/ }));
    await screen.findByText('main.rs');
    expect(client.listProject).toHaveBeenCalledTimes(2);
  });

  it('says an empty directory is empty, and shows a refusal as a sentence', async () => {
    const client = fakeClient({
      tree: {
        '': { path: '', entries: [dir('empty', 'empty')] },
        empty: { path: 'empty', entries: [] },
      },
    });
    renderPanel(client);
    await screen.findByText('empty');
    fireEvent.click(screen.getByRole('button', { name: /^empty/ }));
    expect(await screen.findByText('Empty.')).toBeInTheDocument();

    const refused = fakeClient({ tree: { '': { path: '', entries: [], error: 'unknown session' } } });
    renderPanel(refused);
    expect(await screen.findByRole('alert')).toHaveTextContent('unknown session');
  });
});

describe('FilesPanel — the viewer', () => {
  const TREE = {
    '': {
      path: '',
      entries: [
        dir('src', 'src'), dir('media', 'media'),
        file('README.md', 'README.md'), file('shot.png', 'shot.png'), file('blob.bin', 'blob.bin'),
      ],
    },
    src: { path: 'src', entries: [file('main.rs', 'src/main.rs')] },
    media: {
      path: 'media',
      entries: [file('logo.svg', 'media/logo.svg'), file('song.mp3', 'media/song.mp3'), file('film.mp4', 'media/film.mp4')],
    },
  };

  it('reads the clicked file: path, size, highlighted text, and no way to edit it', async () => {
    const client = fakeClient({
      tree: TREE,
      files: { 'src/main.rs': { kind: 'text', path: 'src/main.rs', content: 'fn main() {}\n', truncated: false, bytes: 13 } },
    });
    const { container } = renderPanel(client);
    await screen.findByText('src');
    fireEvent.click(screen.getByRole('button', { name: /^src/ }));
    fireEvent.click(await screen.findByRole('button', { name: 'main.rs' }));

    await waitFor(() => expect(container.querySelector('.files__file-path').textContent).toBe('src/main.rs'));
    expect(container.querySelector('.files__file-size').textContent).toBe('13 B');
    expect(client.readProjectFile).toHaveBeenCalledWith('s1', 'src/main.rs');
    // A text file can be read bigger than the pane (the dialog), so it carries a View button.
    expect(screen.getByRole('button', { name: 'View' })).toBeInTheDocument();
    // Highlighted as Rust (the grammar the extension asked for), and read-only: no input, no
    // textarea, no contenteditable.
    expect(container.querySelector('code.language-rust')).not.toBeNull();
    expect(container.querySelector('input, textarea, [contenteditable="true"]')).toBeNull();
  });

  it('re-reads the file with Reload (the agent may have changed it)', async () => {
    const client = fakeClient({
      tree: TREE,
      files: { 'README.md': { kind: 'text', path: 'README.md', content: '# hi', truncated: false, bytes: 4 } },
    });
    const { container } = renderPanel(client);
    await screen.findByText('src');
    fireEvent.click(screen.getByRole('button', { name: 'README.md' }));
    await waitFor(() => expect(container.querySelector('.files__file-path')).not.toBeNull());
    expect(client.readProjectFile).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole('button', { name: 'Reload' }));
    await waitFor(() => expect(client.readProjectFile).toHaveBeenCalledTimes(2));
    expect(client.readProjectFile).toHaveBeenLastCalledWith('s1', 'README.md');
    // Markdown is highlighted as markdown, not as code.
    expect(container.querySelector('code.language-markdown')).not.toBeNull();
  });

  it('draws an image from the session file endpoint', async () => {
    const client = fakeClient({ tree: TREE, files: { 'shot.png': { kind: 'image', path: 'shot.png', format: 'png', bytes: 12 } } });
    const { container } = renderPanel(client);
    await screen.findByText('src');
    fireEvent.click(screen.getByRole('button', { name: 'shot.png' }));

    const image = await waitFor(() => {
      const found = container.querySelector('.files__image');
      expect(found).not.toBeNull();
      return found;
    });
    expect(image.getAttribute('src')).toMatch(/^\/api\/sessions\/s1\/file\?path=shot\.png&v=[a-z0-9]+$/);
    expect(container.querySelector('code')).toBeNull();
    expect(container.querySelector('.files__file-size').textContent).toBe('12 B');
  });

  it('plays sound and film with the browser\'s own players, and offers View only for the picture', async () => {
    const client = fakeClient({
      tree: TREE,
      files: {
        'media/logo.svg': { kind: 'image', path: 'media/logo.svg', format: 'svg', media: 'image/svg+xml', bytes: 53 },
        'media/song.mp3': { kind: 'audio', path: 'media/song.mp3', format: 'mp3', media: 'audio/mpeg', bytes: 2048 },
        'media/film.mp4': { kind: 'video', path: 'media/film.mp4', format: 'mp4', media: 'video/mp4', bytes: 4096 },
      },
    });
    const { container } = renderPanel(client);
    await screen.findByText('media');
    fireEvent.click(screen.getByRole('button', { name: /^media/ }));
    await screen.findByRole('button', { name: 'song.mp3' });

    // Sound: an `<audio>` player pointed at the session's file endpoint — and no View button, because
    // the player already is everything there is to see.
    fireEvent.click(screen.getByRole('button', { name: 'song.mp3' }));
    const audio = await waitFor(() => {
      const found = container.querySelector('audio.files__audio');
      expect(found).not.toBeNull();
      return found;
    });
    expect(audio.getAttribute('src')).toBe('/api/sessions/s1/file?path=media%2Fsong.mp3');
    expect(audio.hasAttribute('controls')).toBe(true);
    expect(screen.queryByRole('button', { name: 'View' })).toBeNull();

    // Film: a `<video>` player, same endpoint, and no View button either (it gets Full screen).
    fireEvent.click(screen.getByRole('button', { name: 'film.mp4' }));
    const video = await waitFor(() => {
      const found = container.querySelector('video.files__video');
      expect(found).not.toBeNull();
      return found;
    });
    expect(video.getAttribute('src')).toBe('/api/sessions/s1/file?path=media%2Ffilm.mp4');
    expect(screen.queryByRole('button', { name: 'View' })).toBeNull();

    // An SVG is a picture, not source: drawn as an image, from the same endpoint — and with no
    // volume control, because there is nothing to hear.
    fireEvent.click(screen.getByRole('button', { name: 'logo.svg' }));
    await waitFor(() => expect(container.querySelector('.files__file-path').textContent).toBe('media/logo.svg'));
    expect(container.querySelector('.files__image').getAttribute('src')).toMatch(/^\/api\/sessions\/s1\/file\?path=media%2Flogo\.svg&v=[a-z0-9]+$/);
    expect(container.querySelector('code')).toBeNull();
    expect(container.querySelector('.files__volume')).toBeNull();
    expect(screen.getByRole('button', { name: 'View' })).toBeInTheDocument();
  });

  it('carries a volume control for sound and film, in the pane', async () => {
    const client = fakeClient({
      tree: TREE,
      files: {
        'media/song.mp3': { kind: 'audio', path: 'media/song.mp3', format: 'mp3', media: 'audio/mpeg', bytes: 2048 },
        'media/film.mp4': { kind: 'video', path: 'media/film.mp4', format: 'mp4', media: 'video/mp4', bytes: 4096 },
      },
    });
    const { container } = renderPanel(client);
    await screen.findByText('media');
    fireEvent.click(screen.getByRole('button', { name: /^media/ }));
    fireEvent.click(await screen.findByRole('button', { name: 'song.mp3' }));

    // The pane's control drives the element that is playing…
    const slider = await screen.findByLabelText('Volume');
    const audio = container.querySelector('audio.files__audio');
    expect(container.querySelector('.files__volume')).not.toBeNull();
    fireEvent.change(slider, { target: { value: '0.4' } });
    expect(audio.volume).toBeCloseTo(0.4, 5);
    expect(screen.getByText('40%')).toBeInTheDocument();

    // …and it is the *film's* player that gets the next one: switching files swaps the element.
    fireEvent.click(screen.getByRole('button', { name: 'film.mp4' }));
    const film = await waitFor(() => {
      const found = container.querySelector('video.files__video');
      expect(found).not.toBeNull();
      return found;
    });
    expect(film.volume).toBeCloseTo(0.4, 5);
  });

  it('opens a text file in the dialog, and expands and restores from the top', async () => {
    const client = fakeClient({
      tree: TREE,
      files: {
        'src/main.rs': { kind: 'text', path: 'src/main.rs', content: 'fn main() {}\n', truncated: false, bytes: 13 },
      },
    });
    const { container } = renderPanel(client);
    await screen.findByText('src');
    fireEvent.click(screen.getByRole('button', { name: /^src/ }));
    fireEvent.click(await screen.findByRole('button', { name: 'main.rs' }));
    await waitFor(() => expect(container.querySelector('.files__file-path')).not.toBeNull());

    // The button is in the viewer's header, and it opens the dialog — read-only, as the pane is.
    fireEvent.click(screen.getByRole('button', { name: 'View' }));
    const dialog = await screen.findByRole('dialog', { name: 'View src/main.rs' });
    const modal = dialog.querySelector('.file-modal');
    expect(modal).not.toBeNull();
    expect(modal.classList.contains('file-modal--full')).toBe(false);
    expect(dialog.querySelector('.file-modal__size').textContent).toBe('13 B');
    // The same text, highlighted the same way, and nothing to edit it with.
    expect(dialog.querySelector('code.language-rust')).not.toBeNull();
    expect(dialog.textContent).toContain('fn main() {}');
    expect(dialog.querySelector('input, textarea, [contenteditable="true"]')).toBeNull();
    expect(dialog.querySelector('.file-modal__body--text')).not.toBeNull();

    // Expand fills the browser area, and Restore (the same control, at the top) puts it back.
    fireEvent.click(within(dialog).getByRole('button', { name: 'Expand' }));
    expect(modal.classList.contains('file-modal--full')).toBe(true);
    expect(dialog.classList.contains('file-modal__overlay--full')).toBe(true);
    const restore = within(dialog).getByRole('button', { name: 'Restore' });
    expect(restore.getAttribute('aria-pressed')).toBe('true');
    fireEvent.click(restore);
    expect(modal.classList.contains('file-modal--full')).toBe(false);

    // Escape closes it, and the viewer is still there.
    fireEvent.keyDown(window, { key: 'Escape' });
    await waitFor(() => expect(screen.queryByRole('dialog', { name: /^View / })).toBeNull());
    expect(container.querySelector('.files__file-path').textContent).toBe('src/main.rs');

    // The × closes it too.
    fireEvent.click(screen.getByRole('button', { name: 'View' }));
    const again = await screen.findByRole('dialog', { name: 'View src/main.rs' });
    fireEvent.click(within(again).getByRole('button', { name: 'Close' }));
    await waitFor(() => expect(screen.queryByRole('dialog', { name: /^View / })).toBeNull());
  });

  it('wraps a long line in the dialog instead of scrolling sideways, and leaves the pane scrolling', async () => {
    // One unbroken run of text with no space in it: what a horizontal scrollbar is made of, and the
    // case `overflow-wrap: anywhere` exists for — `pre-wrap` alone cannot break inside a word.
    const long = `const blob = '${'QUJD'.repeat(40)}';\n`;
    const client = fakeClient({
      tree: TREE,
      files: { 'src/main.rs': { kind: 'text', path: 'src/main.rs', content: long, truncated: false, bytes: long.length } },
    });
    const { container } = renderPanel(client);
    await screen.findByText('src');
    fireEvent.click(screen.getByRole('button', { name: /^src/ }));
    fireEvent.click(await screen.findByRole('button', { name: 'main.rs' }));

    // The pane keeps the file's lines as they are: it is a narrow column, and it scrolls.
    const pane = await waitFor(() => {
      const found = container.querySelector('.files__viewer code.language-rust');
      expect(found).not.toBeNull();
      return found;
    });
    expect(pane.style.whiteSpace).toBe('pre');

    // The dialog turns the same line over: `pre-wrap` keeps the file's indentation and its own line
    // breaks, and adds a break only where a line would run past the edge.
    fireEvent.click(screen.getByRole('button', { name: 'View' }));
    const dialog = await screen.findByRole('dialog', { name: 'View src/main.rs' });
    const code = dialog.querySelector('code.language-rust');
    expect(code.style.whiteSpace).toBe('pre-wrap');
    // …and a run with no space in it breaks rather than forcing the scrollbar back on its own.
    expect(code.style.overflowWrap || code.style.getPropertyValue('overflow-wrap')).toBe('anywhere');
    expect(code.textContent).toContain('QUJD');
  });

  it('opens a picture in the dialog, from a click on the picture itself', async () => {
    const client = fakeClient({ tree: TREE, files: { 'shot.png': { kind: 'image', path: 'shot.png', format: 'png', bytes: 12 } } });
    const { container } = renderPanel(client);
    await screen.findByText('src');
    fireEvent.click(screen.getByRole('button', { name: 'shot.png' }));
    const pane = await waitFor(() => {
      const found = container.querySelector('.files__image');
      expect(found).not.toBeNull();
      return found;
    });

    // The picture itself is the way in: a button that opens the dialog, never an anchor to a new tab.
    const link = container.querySelector('.files__image-link');
    expect(link.tagName).toBe('BUTTON');
    fireEvent.click(link);

    const dialog = await screen.findByRole('dialog', { name: 'View shot.png' });
    const image = dialog.querySelector('.file-modal__image');
    // The dialog draws the very bytes the pane drew — the same URL, salt and all.
    expect(image.getAttribute('src')).toBe(pane.getAttribute('src'));
    expect(dialog.querySelector('.file-modal__body--image')).not.toBeNull();
    // A picture is not text, and has nothing to play: no code, no volume control.
    expect(dialog.querySelector('code')).toBeNull();
    expect(dialog.querySelector('.volume')).toBeNull();

    // The **View** button in the pane's header opens the same dialog.
    fireEvent.click(within(dialog).getByRole('button', { name: 'Close' }));
    await waitFor(() => expect(screen.queryByRole('dialog', { name: /^View / })).toBeNull());
    fireEvent.click(screen.getByRole('button', { name: 'View' }));
    expect(await screen.findByRole('dialog', { name: 'View shot.png' })).not.toBeNull();
  });

  it('fetches a picture again on Reload: the path is the same, the URL is not', async () => {
    const client = fakeClient({ tree: TREE, files: { 'shot.png': { kind: 'image', path: 'shot.png', format: 'png', bytes: 12 } } });
    const { container } = renderPanel(client);
    await screen.findByText('src');
    fireEvent.click(screen.getByRole('button', { name: 'shot.png' }));
    const before = (await waitFor(() => {
      const found = container.querySelector('.files__image');
      expect(found).not.toBeNull();
      return found;
    })).getAttribute('src');

    fireEvent.click(screen.getByRole('button', { name: 'Reload' }));
    await waitFor(() => expect(container.querySelector('.files__image').getAttribute('src')).not.toBe(before));
    // The file is re-read *and* re-fetched: a new salt is the only thing that makes the browser ask
    // for a path it already has — which is what a rewritten picture at the same path needs.
    expect(client.readProjectFile).toHaveBeenCalledTimes(2);
    const after = container.querySelector('.files__image').getAttribute('src');
    expect(after).toMatch(/^\/api\/sessions\/s1\/file\?path=shot\.png&v=[a-z0-9]+$/);
    expect(after.replace(/&v=.*/, '')).toBe(before.replace(/&v=.*/, ''));
  });

  it('says a long file is truncated in the dialog too', async () => {
    const client = fakeClient({
      tree: TREE,
      files: { 'README.md': { kind: 'text', path: 'README.md', content: 'x'.repeat(10), truncated: true, bytes: 4096 } },
    });
    renderPanel(client);
    await screen.findByText('src');
    fireEvent.click(screen.getByRole('button', { name: 'README.md' }));
    await screen.findByText(/Showing the first 10 B of 4 KB/);

    fireEvent.click(screen.getByRole('button', { name: 'View' }));
    const dialog = await screen.findByRole('dialog', { name: 'View README.md' });
    expect(within(dialog).getByText(/Showing the first 10 B of 4 KB/)).toBeInTheDocument();
  });

  it('gives a film a Full screen button, and leaves it out where the browser cannot do it', async () => {
    // happy-dom has no Fullscreen API at all, so the button appears only once one is there — which
    // is also the honest behaviour for a browser without it. *Leaving* full screen is the browser's
    // own (Escape, or the control its full-screen chrome carries), so there is nothing else here:
    // while the film is the full-screen element this pane is behind it.
    const client = fakeClient({
      tree: TREE,
      files: { 'media/film.mp4': { kind: 'video', path: 'media/film.mp4', format: 'mp4', media: 'video/mp4', bytes: 4096 } },
    });
    const { container, unmount } = renderPanel(client);
    await screen.findByText('media');
    fireEvent.click(screen.getByRole('button', { name: /^media/ }));
    fireEvent.click(await screen.findByRole('button', { name: 'film.mp4' }));
    await waitFor(() => expect(container.querySelector('video.files__video')).not.toBeNull());
    expect(screen.queryByRole('button', { name: 'Full screen' })).toBeNull();
    unmount();

    // With the API present, the film's own element is what fills the screen.
    const asked = [];
    HTMLMediaElement.prototype.requestFullscreen = function fullscreen() {
      asked.push(this);
      return Promise.resolve();
    };
    try {
      const panel = renderPanel(client);
      await screen.findByText('media');
      fireEvent.click(screen.getByRole('button', { name: /^media/ }));
      fireEvent.click(await screen.findByRole('button', { name: 'film.mp4' }));
      const player = await waitFor(() => {
        const found = panel.container.querySelector('video.files__video');
        expect(found).not.toBeNull();
        return found;
      });

      fireEvent.click(screen.getByRole('button', { name: 'Full screen' }));
      expect(asked).toEqual([player]);

      // A browser that *refuses* (a policy, a missing gesture) is not a crash: the rejection is
      // swallowed and the pane stays as it was.
      HTMLMediaElement.prototype.requestFullscreen = () => Promise.reject(new Error('denied'));
      fireEvent.click(screen.getByRole('button', { name: 'Full screen' }));
      await waitFor(() => expect(panel.container.querySelector('video.files__video')).not.toBeNull());
    } finally {
      delete HTMLMediaElement.prototype.requestFullscreen;
    }
  });

  it('says a binary is not text instead of showing mojibake', async () => {
    const client = fakeClient({ tree: TREE, files: { 'blob.bin': { kind: 'binary', path: 'blob.bin', bytes: 6 } } });
    const { container } = renderPanel(client);
    await screen.findByText('src');
    fireEvent.click(screen.getByRole('button', { name: 'blob.bin' }));

    expect(await screen.findByText(/Not a text file/)).toBeInTheDocument();
    expect(container.querySelector('code')).toBeNull();
  });

  it('says when a long file came back truncated', async () => {
    const client = fakeClient({
      tree: TREE,
      files: { 'README.md': { kind: 'text', path: 'README.md', content: 'x'.repeat(10), truncated: true, bytes: 4096 } },
    });
    const { container } = renderPanel(client);
    await screen.findByText('src');
    fireEvent.click(screen.getByRole('button', { name: 'README.md' }));

    expect(await screen.findByText(/Showing the first 10 B of 4 KB/)).toBeInTheDocument();
  });

  it('shows a read failure as a sentence, with the header still naming the file', async () => {
    const client = fakeClient({ tree: TREE, files: { 'README.md': { kind: 'error', path: 'README.md', error: 'the path must stay inside the workspace' } } });
    const { container } = renderPanel(client);
    await screen.findByText('src');
    fireEvent.click(screen.getByRole('button', { name: 'README.md' }));

    expect(await screen.findByRole('alert')).toHaveTextContent('the path must stay inside the workspace');
    expect(container.querySelector('.files__file-path').textContent).toBe('README.md');
  });

  it('opens a file at its top, and keeps the reader\'s place on Reload', async () => {
    // The pane is one DOM element across files, so opening another file has to scroll it back by
    // hand — and a *reload* of the same file must not throw the reader back to the top.
    const client = fakeClient({
      tree: TREE,
      files: {
        'README.md': { kind: 'text', path: 'README.md', content: '# hi', truncated: false, bytes: 4 },
        'src/main.rs': { kind: 'text', path: 'src/main.rs', content: 'fn main() {}', truncated: false, bytes: 12 },
      },
    });
    const { container } = renderPanel(client);
    await screen.findByText('src');
    fireEvent.click(screen.getByRole('button', { name: 'README.md' }));
    await waitFor(() => expect(container.querySelector('.files__file-path')).not.toBeNull());

    // happy-dom lays nothing out, so the pane's scroll position is stubbed with a real property.
    const pane = () => container.querySelector('.files__file-body');
    Object.defineProperty(pane(), 'scrollTop', { value: 240, writable: true, configurable: true });

    // Reload keeps the pane — and so the reader's place: the file already on screen stays there
    // while the answer is in flight (the button says so).
    fireEvent.click(screen.getByRole('button', { name: 'Reload' }));
    expect(screen.getByRole('button', { name: 'Reloading…' })).toBeDisabled();
    await waitFor(() => expect(client.readProjectFile).toHaveBeenCalledTimes(2));
    expect(pane()).toBe(container.querySelector('.files__file-body'), 'the same pane element');
    expect(pane().scrollTop).toBe(240);

    // …and opening another file starts at its top.
    fireEvent.click(screen.getByRole('button', { name: /^src/ }));
    fireEvent.click(await screen.findByRole('button', { name: 'main.rs' }));
    await waitFor(() => expect(container.querySelector('.files__file-path').textContent).toBe('src/main.rs'));
    expect(pane().scrollTop).toBe(0);
  });

  it('starts the next project over when the session changes', async () => {
    const client = fakeClient({
      tree: { '': { path: '', entries: [file('one.txt', 'one.txt')] } },
      files: { 'one.txt': { kind: 'text', path: 'one.txt', content: 'one', truncated: false, bytes: 3 } },
    });
    const { container, rerender } = renderPanel(client);
    await screen.findByText('one.txt');
    fireEvent.click(screen.getByRole('button', { name: 'one.txt' }));
    await waitFor(() => expect(container.querySelector('.files__file-path')).not.toBeNull());

    rerender(<FilesPanel client={client} sessionId="s2" />);
    // Nothing of the previous session's file is left on screen, and the tree is re-read.
    expect(container.querySelector('.files__file-path')).toBeNull();
    await waitFor(() => expect(client.listProject).toHaveBeenLastCalledWith('s2', ''));
  });
});

describe('VolumeControl — the level of a player', () => {
  /// A stand-in for a media element: the control only reads and writes these three properties.
  function fakeMedia() {
    return { volume: 1, muted: false };
  }

  it('drives the element\'s volume and remembers the level', () => {
    const media = fakeMedia();
    const { rerender } = render(<VolumeControl media={media} />);
    // The browser's default is full; the control shows it.
    expect(screen.getByLabelText('Volume').value).toBe('1');
    expect(screen.getByText('100%')).toBeInTheDocument();

    fireEvent.change(screen.getByLabelText('Volume'), { target: { value: '0.35' } });
    expect(media.volume).toBeCloseTo(0.35, 5);
    expect(screen.getByText('35%')).toBeInTheDocument();
    expect(localStorage.getItem(VOLUME_KEY)).toBe('0.35');

    // A player that appears later starts at the remembered level.
    const next = fakeMedia();
    rerender(<VolumeControl media={next} />);
    expect(next.volume).toBeCloseTo(0.35, 5);
  });

  it('mutes and unmutes without forgetting the level', () => {
    const media = fakeMedia();
    render(<VolumeControl media={media} />);
    fireEvent.change(screen.getByLabelText('Volume'), { target: { value: '0.5' } });

    const mute = screen.getByRole('button', { name: 'Mute' });
    fireEvent.click(mute);
    expect(media.muted).toBe(true);
    expect(screen.getByRole('button', { name: 'Unmute' }).getAttribute('aria-pressed')).toBe('true');
    expect(screen.getByText('muted')).toBeInTheDocument();
    // Muting is not a level: the slider keeps where it was.
    expect(screen.getByLabelText('Volume').value).toBe('0.5');

    fireEvent.click(screen.getByRole('button', { name: 'Unmute' }));
    expect(media.muted).toBe(false);
    expect(media.volume).toBeCloseTo(0.5, 5);

    // Moving the slider to a level is asking to hear it: it unmutes.
    fireEvent.click(screen.getByRole('button', { name: 'Mute' }));
    fireEvent.change(screen.getByLabelText('Volume'), { target: { value: '0.8' } });
    expect(media.muted).toBe(false);
    expect(media.volume).toBeCloseTo(0.8, 5);
  });

  it('falls back to full volume when nothing was chosen, or the choice is nonsense', () => {
    expect(readVolume({ getItem: () => null })).toBe(DEFAULT_VOLUME);
    expect(readVolume({ getItem: () => '2' })).toBe(DEFAULT_VOLUME);
    expect(readVolume({ getItem: () => 'nope' })).toBe(DEFAULT_VOLUME);
    expect(readVolume({ getItem: () => '0.25' })).toBe(0.25);
    // A storage that throws (private mode) is not a crash.
    expect(readVolume({ getItem: () => { throw new Error('denied'); } })).toBe(DEFAULT_VOLUME);
  });
});

describe('Notebook — the Files tab', () => {
  it('is the first tab, and renders the panel for the selected session', async () => {
    const client = fakeClient({ tree: { '': { path: '', entries: [file('README.md', 'README.md')] } } });
    const { container } = render(<Notebook client={client} sessionId="s1" />);

    const tabs = [...container.querySelectorAll('[role="tab"]')].map((tab) => tab.textContent);
    expect(tabs[0]).toContain('Files');
    // The machines, their recipes and the image library are one tab of their own, before the
    // deployment's skills (`VmPanel.jsx`); the session's desktop is a button in the conversation
    // header, not a tab (`Desktop.test.jsx`).
    expect(tabs[1]).toContain('Virtual machines');
    // …and the containers of this session's workspace, with the harness's image store, as one tab
    // (`ContainersPanel.jsx`).
    expect(tabs[2]).toContain('Containers');
    expect(tabs[3]).toContain('Skills');
    expect(tabs).toHaveLength(4);
    expect(screen.getByRole('tab', { name: 'Files' }).getAttribute('aria-selected')).toBe('true');
    expect(await screen.findByText('README.md')).toBeInTheDocument();
    expect(client.listProject).toHaveBeenCalledWith('s1', '');
  });

  it('draws neither the machines nor the containers for a full-access workspace, and both for a sandboxed one', () => {
    // The pair (§8): a filter that withdrew the two tabs for everybody would pass the first half alone.
    const sandboxed = fakeClient({ containers: true, fullAccess: false });
    const first = render(<Notebook client={sandboxed} sessionId="s1" />);
    let tabs = [...first.container.querySelectorAll('[role="tab"]')].map((tab) => tab.textContent);
    expect(tabs.some((label) => label.includes('Virtual machines'))).toBe(true);
    expect(tabs.some((label) => label.includes('Containers'))).toBe(true);
    cleanup();

    // A full-access workspace has no machines and no containers (`specs/full-access-specs.md` §5.2), so
    // the notebook does not offer what cannot happen — while the tabs that are the session's own work
    // (Files, Skills) stay.
    const dangerous = fakeClient({ containers: true, fullAccess: true });
    const { container } = render(<Notebook client={dangerous} sessionId="s1" />);
    tabs = [...container.querySelectorAll('[role="tab"]')].map((tab) => tab.textContent);
    expect(tabs.some((label) => label.includes('Virtual machines'))).toBe(false);
    expect(tabs.some((label) => label.includes('Containers'))).toBe(false);
    expect(tabs[0]).toContain('Files');
    expect(tabs[tabs.length - 1]).toContain('Skills');
    expect(tabs).toHaveLength(2);
  });

  it('offers no Containers tab at all when the workspace has the feature off', () => {
    // The operator's ask: *"containers tab should not appear at all if containers are disabled for the
    // workspace"* — the tab is the workspace's own answer, not a tab whose every action is refused.
    const client = fakeClient({ containers: false });
    const { container } = render(<Notebook client={client} sessionId="s1" />);
    const tabs = [...container.querySelectorAll('[role="tab"]')].map((tab) => tab.textContent);
    expect(tabs.some((label) => label.includes('Containers'))).toBe(false);
    expect(tabs.some((label) => label.includes('Virtual machines'))).toBe(true);
    expect(tabs).toHaveLength(3);
  });
});
