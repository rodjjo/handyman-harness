import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor, act } from '@testing-library/react';
import Notebook from '../src/Notebook.jsx';
import ConversationPanel from '../src/ConversationPanel.jsx';
import DesktopModal from '../src/DesktopModal.jsx';
import { HarnessClient } from '../src/client.js';

/**
 * The desktop view: the conversation header's button, its availability gate, and the noVNC
 * viewer. (The button used to be a tab of the right-hand notebook; it is one small control beside
 * the connection state now, and the tests moved with it.)
 *
 * The screen is **per session** (each in its own namespaces, always `:0`), so these tests
 * pin exactly that: the status comes from `GET /api/desktop?session_id=…`, the socket from
 * `/ws/vnc?session_id=…`, the button is inert unless the backend reports the feature, and
 * asking for a screen that is not up yet starts it. noVNC itself is mocked — it is a
 * third-party browser client whose job is to render a framebuffer, not something to
 * re-test here.
 */

const novnc = vi.hoisted(() => ({ instances: [] }));

vi.mock('@novnc/novnc', () => ({
  default: class FakeRFB {
    constructor(target, url, options) {
      this.target = target;
      this.url = url;
      this.options = options;
      this.handlers = {};
      this.disconnected = false;
      novnc.instances.push(this);
    }
    addEventListener(name, handler) {
      (this.handlers[name] = this.handlers[name] || []).push(handler);
    }
    disconnect() {
      this.disconnected = true;
    }
    fire(name, detail) {
      (this.handlers[name] || []).forEach((handler) => handler({ detail }));
    }
  },
}));

const SESSION = 'sess-1';

const AVAILABLE = {
  available: true,
  running: true,
  display: ':0',
  // The X socket, in the session's own runtime directory — the shape the in-process server
  // reports (there is no VNC socket any more: the RFB server is this process).
  socket: '/db/runtime/sess-1/tmp/.X11-unix/X0',
  geometry: '1280x800',
  reason: null,
  isolated: true,
  runtime_dir: '/db/runtime/sess-1',
  xauthority: '/tmp/.Xauthority',
};

const IDLE = { ...AVAILABLE, running: false };

const UNAVAILABLE = {
  ...AVAILABLE,
  available: false,
  running: false,
  reason: 'the desktop view needs Xvfb, x11vnc, xauth (the x11-xserver-utils package) installed and on PATH',
};

// A workspace with the desktop switched off: the backend says so, and the button stays — disabled,
// with the operator's own sentence under it.
const DISABLED_FOR_WORKSPACE = {
  ...AVAILABLE,
  available: false,
  running: false,
  reason: "the desktop is disabled for workspace 'plain'; enable it in the workspace's settings",
};

function fakeClient(desktop, { onStart, fullAccess = false } = {}) {
  let current = desktop;
  return {
    subscribe: () => () => {},
    getDesktop: () => current,
    // The workspace record the panel reads the mode from: absent for a sandboxed session, which is what
    // every other test here is. `loadDesktop` and `startDesktop` are spies so a test can assert the
    // header asks for **nothing** when the label has replaced the button (§5.2).
    workspaceForSession: () => (fullAccess ? { full_access: 'enabled' } : null),
    desktopSocketUrl: (sessionId) => `ws://127.0.0.1:8080/ws/vnc?session_id=${sessionId ?? ''}`,
    loadDesktop: vi.fn(async () => current),
    startDesktop: vi.fn(async () => {
      onStart?.();
      current = { ...current, running: true };
      return current;
    }),
    getProviders: () => [],
    loadProviders: async () => [],
    // The conversation panel owns the *active session*: it needs the session's snapshot, its socket
    // and the calls the composer makes, even though these tests only look at the header.
    getSession: (id) => (id === SESSION
      ? { id: SESSION, name: 'plain', status: 'online', rows: [], queue: [], sending: false, workspaceId: 'ws-1' }
      : null),
    getWorkspaces: () => [],
    getContextLength: () => null,
    connect: () => {},
    disconnect: () => {},
    sendMessage: async () => ({ status: 'ok' }),
    stopSession: async () => ({ status: 'ok' }),
    // The Notebook mounts its other tabs too, so their panels need an answer: an empty
    // project and an empty skill library. Without these, `listProject` is `undefined`
    // and the panel's effect rejects *after* the test that triggered it finished, which
    // vitest reports as an unhandled error (and which could hide a real one).
    listProject: async (sessionId, path) => ({ path, entries: [] }),
    readProjectFile: async (sessionId, path) => ({ kind: 'text', path, text: '' }),
    getSkills: () => ({ skills: [], pending: [], enabled: 0 }),
    saveSkill: async () => ({}),
    deleteSkill: async () => ({}),
    setSkillEnabled: async () => ({}),
    approveSkill: async () => ({}),
    rejectSkill: async () => ({}),
  };
}

describe('HarnessClient desktop status', () => {
  afterEach(() => cleanup());

  it('loads one session\'s status and keeps it per session', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => AVAILABLE };
      },
      WebSocketImpl: () => ({ close() {}, send() {} }),
    });
    const status = await client.loadDesktop(SESSION);
    expect(calls[0].url).toContain(`/api/desktop?session_id=${SESSION}`);
    expect(status).toEqual(AVAILABLE);
    expect(client.getDesktop(SESSION).running).toBe(true);
    expect(client.getDesktop('another-session')).toBeNull();
  });

  it('starts one session\'s screen with POST /api/desktop', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => AVAILABLE };
      },
      WebSocketImpl: () => ({ close() {}, send() {} }),
    });
    const status = await client.startDesktop(SESSION);
    expect(calls[0].url.endsWith('/api/desktop')).toBe(true);
    expect(calls[0].opts.method).toBe('POST');
    expect(JSON.parse(calls[0].opts.body)).toEqual({ session_id: SESSION });
    expect(status.running).toBe(true);
    expect(client.getDesktop(SESSION).running).toBe(true);
  });

  it('reports the feature unavailable when the endpoint cannot be reached', async () => {
    const client = new HarnessClient({
      fetchImpl: async () => {
        throw new Error('offline');
      },
      WebSocketImpl: () => ({ close() {}, send() {} }),
    });
    const status = await client.loadDesktop(SESSION);
    expect(status.available).toBe(false);
    expect(status.reason).toBeTruthy();
  });

  it('points noVNC at the session\'s bridge', () => {
    const client = new HarnessClient({ WebSocketImpl: () => ({ close() {}, send() {} }) });
    // The bridge is served by the same origin as the app, and names the session: each screen
    // has its own socket.
    expect(client.desktopSocketUrl(SESSION)).toMatch(/^ws:\/\/[^/]+\/ws\/vnc\?session_id=sess-1$/);
  });
});

describe('ConversationPanel — the desktop button', () => {
  afterEach(() => {
    cleanup();
    novnc.instances = [];
  });

  /// The header of the conversation panel: the button is beside the connection state, so there is no
  /// tab to open first.
  function renderDesktop(client) {
    return render(<ConversationPanel client={client} sessionId={SESSION} />);
  }

  it('offers the session\'s screen from the header, disabled when it cannot run here', () => {
    renderDesktop(fakeClient(UNAVAILABLE));
    const button = screen.getByRole('button', { name: 'Start the desktop' });
    expect(button.disabled).toBe(true);
    // Why it cannot, and what it would do, are the button's own tooltip — there is no paragraph
    // explaining a button in the conversation header any more.
    expect(button.getAttribute('title')).toBe(UNAVAILABLE.reason);

    // …and clicking it opens nothing.
    fireEvent.click(button);
    expect(screen.queryByRole('dialog', { name: 'Desktop' })).toBeNull();
  });

  it('keeps the button, disabled, when the workspace has the feature switched off', () => {
    renderDesktop(fakeClient(DISABLED_FOR_WORKSPACE));
    const button = screen.getByRole('button', { name: 'Start the desktop' });
    expect(button.disabled).toBe(true);
    expect(button.getAttribute('title')).toBe(DISABLED_FOR_WORKSPACE.reason);
    fireEvent.click(button);
    expect(screen.queryByRole('dialog', { name: 'Desktop' })).toBeNull();
  });

  it('says it is checking rather than inventing a reason before the status arrives', () => {
    // The panel renders before the status for this session has been read. Saying "no backend" there is
    // a lie a live probe caught; "checking" is the honest state, and the button must not be clickable
    // until we know what it will do.
    const client = fakeClient(IDLE);
    client.getDesktop = () => null;
    client.loadDesktop = () => new Promise(() => {}); // never resolves: still loading
    renderDesktop(client);

    const button = screen.getByRole('button', { name: 'Checking the screen…' });
    expect(button.disabled).toBe(true);
    expect(button.getAttribute('title')).toMatch(/Checking this session's screen/);
    expect(screen.queryByText(/no display backend available/)).toBeNull();
    expect(screen.queryByText(/Xvfb and x11vnc/)).toBeNull();
  });

  it('starts this session\'s screen and opens the viewer', async () => {
    // The screen is per session and starts lazily: "Show desktop" would open a viewer that can only
    // fail, so the button says what it will do and asks the backend for a screen.
    let starts = 0;
    renderDesktop(fakeClient(IDLE, { onStart: () => { starts += 1; } }));
    const button = screen.getByRole('button', { name: 'Start the desktop' });
    expect(button.disabled).toBe(false);

    fireEvent.click(button);
    await waitFor(() => expect(starts).toBe(1));
    expect(await screen.findByRole('dialog', { name: 'Desktop' })).toBeTruthy();
  });

  it('replaces the button with the danger label in a full-access workspace, and asks for nothing', async () => {
    // The pair, the other way round: a sandboxed session of the same shape still gets its button.
    const sandboxed = fakeClient(AVAILABLE);
    const first = renderDesktop(sandboxed);
    expect(screen.getByRole('button', { name: 'Show desktop' })).toBeTruthy();
    cleanup();

    const client = fakeClient(AVAILABLE, { fullAccess: true });
    renderDesktop(client);
    // No button — for a screen that does not exist — and no `aria-label` pretending to be one.
    expect(screen.queryByRole('button', { name: /Desktop/ })).toBeNull();
    const label = screen.getByText('Danger - full access mode');
    expect(label.tagName).toBe('SPAN');
    expect(label.getAttribute('title')).toBe(
      'this workspace runs commands as you, on this machine: no sandbox, no virtual screen, no machines, no containers',
    );
    // The label is not a control in disguise: no handler, no status read, no viewer.
    fireEvent.click(label);
    expect(screen.queryByRole('dialog', { name: 'Desktop' })).toBeNull();
    expect(client.startDesktop).not.toHaveBeenCalled();
    expect(client.loadDesktop).not.toHaveBeenCalled();
  });

  it('opens the viewer when the desktop is already up', async () => {
    renderDesktop(fakeClient(AVAILABLE));
    const button = screen.getByRole('button', { name: 'Show desktop' });
    expect(button.disabled).toBe(false);
    // The operator is told exactly which display the viewer is watching, in the button's hint…
    expect(button.getAttribute('title')).toContain(':0');

    fireEvent.click(button);
    const dialog = await screen.findByRole('dialog', { name: 'Desktop' });
    expect(dialog).toBeTruthy();

    // noVNC got the bridge URL and the element to render into.
    await waitFor(() => expect(novnc.instances).toHaveLength(1));
    expect(novnc.instances[0].url).toBe(`ws://127.0.0.1:8080/ws/vnc?session_id=${SESSION}`);
    expect(novnc.instances[0].target.className).toBe('desktop__screen');
    // …and the viewer's own header says which display, and at what size.
    expect(dialog.textContent).toContain(':0');
    expect(dialog.textContent).toContain('1280x800');

    // Closing disconnects the viewer.
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Close desktop' }));
    });
    expect(screen.queryByRole('dialog', { name: 'Desktop' })).toBeNull();
    expect(novnc.instances[0].disconnected).toBe(true);
  });

  it('closes the viewer when another session is selected', async () => {
    // The button follows the selection, so the viewer must too: a screen left open over another
    // session's conversation is watching the wrong machine.
    const client = fakeClient(AVAILABLE);
    client.getSession = (id) => ({ id, name: id, status: 'online', rows: [], queue: [], sending: false, workspaceId: 'ws-1' });
    const view = render(<ConversationPanel client={client} sessionId="sess-1" />);
    fireEvent.click(await screen.findByRole('button', { name: 'Show desktop' }));
    expect(await screen.findByRole('dialog', { name: 'Desktop' })).toBeTruthy();

    view.rerender(<ConversationPanel client={client} sessionId="sess-2" />);
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Desktop' })).toBeNull());
  });

  it('reads the selected session\'s screen status when the panel mounts', () => {
    // The status is per session: a panel that inherited another session's answer — or a page loaded
    // while a screen was still starting — would leave a button that lies about what it will do.
    const client = fakeClient(AVAILABLE);
    const asked = [];
    client.loadDesktop = (sessionId) => {
      asked.push(sessionId);
      return Promise.resolve(AVAILABLE);
    };
    renderDesktop(client);
    expect(asked).toContain(SESSION);
  });
});

describe('Notebook — the tabs that are left', () => {
  it('has no tool box: the desktop is a button in the conversation header', () => {
    render(<Notebook client={fakeClient(AVAILABLE)} sessionId={SESSION} />);
    expect(screen.queryByRole('tab', { name: 'Tool box' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Show desktop' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Start the desktop' })).toBeNull();
  });

  it('gives the Skills tab its own panel', () => {
    render(<Notebook client={fakeClient(AVAILABLE)} sessionId={SESSION} />);
    fireEvent.click(screen.getByRole('tab', { name: /^Skills/ }));
    expect(screen.getByRole('region', { name: 'Skill library' })).toBeTruthy();
  });

  it('is the notebook\'s only heading-free chrome: the tabs are the navigation', () => {
    // The panel used to carry a "Notebook" title above its own tabs, which said nothing the tabs did
    // not.
    const { container } = render(<Notebook client={fakeClient(AVAILABLE)} sessionId={SESSION} />);
    expect(container.querySelector('.notebook__title')).toBeNull();
    expect(container.querySelector('.notebook__header .notebook__tabs')).not.toBeNull();
  });
});

describe('DesktopModal', () => {
  afterEach(() => {
    cleanup();
    novnc.instances = [];
  });

  it('says on the screen why it is black instead of leaving an empty rectangle', async () => {
    // The screen is black whether it is connecting, disconnected or an empty desktop, so
    // the state has to be written over it — otherwise "it is broken" and "nothing is open
    // on the desktop yet" look the same.
    render(<DesktopModal client={fakeClient(AVAILABLE)} sessionId="sess-1" onClose={() => {}} />);
    await waitFor(() => expect(novnc.instances).toHaveLength(1));
    expect(document.querySelector('.desktop__overlay').textContent).toContain('Connecting to the desktop');

    await act(async () => {
      novnc.instances[0].fire('connect');
    });
    expect(document.querySelector('.desktop__overlay')).toBeNull();

    await act(async () => {
      novnc.instances[0].fire('disconnect', { reason: 'the desktop is not running' });
    });
    const overlay = document.querySelector('.desktop__overlay');
    expect(overlay.textContent).toContain('Disconnected from the desktop');
    expect(overlay.textContent).toContain('the desktop is not running');
  });

  it('says it is waiting for the first frame, then stops saying it', async () => {
    // A freshly connected viewer is black until the first framebuffer arrives, and stays
    // black if the desktop is empty: the header has to distinguish the two.
    render(<DesktopModal client={fakeClient(AVAILABLE)} sessionId="sess-1" onClose={() => {}} />);
    await waitFor(() => expect(novnc.instances).toHaveLength(1));
    await act(async () => {
      novnc.instances[0].fire('connect');
    });
    expect(document.querySelector('.desktop__status').textContent).toContain('waiting for the first frame');
    // No canvas in the test doubles, so the watch gives up after its bounded window.
    await waitFor(
      () => expect(document.querySelector('.desktop__status').textContent).not.toContain('waiting for the first frame'),
      { timeout: 5000 },
    );
  });

  it('retries a dropped connection on its own before asking the operator', async () => {
    // A click can race the harness bringing the desktop up, so a drop heals itself instead
    // of leaving the operator with a black rectangle and no idea what happened.
    render(<DesktopModal client={fakeClient(AVAILABLE)} sessionId="sess-1" onClose={() => {}} />);
    await waitFor(() => expect(novnc.instances).toHaveLength(1));

    await act(async () => {
      novnc.instances[0].fire('disconnect');
    });
    // The retry is deliberately delayed, so this waits real time (bounded).
    await waitFor(() => expect(novnc.instances.length).toBeGreaterThan(1), { timeout: 6000 });
  });

  it('offers Reconnect when the viewer is not connected', async () => {
    // Regression: a viewer that failed once (the desktop was still starting, the harness
    // restarted) stayed dead until the modal was closed and reopened by hand.
    render(<DesktopModal client={fakeClient(AVAILABLE)} sessionId="sess-1" onClose={() => {}} />);
    await waitFor(() => expect(novnc.instances).toHaveLength(1));
    // While connecting there is nothing to reconnect to yet… but the offer is there.
    expect(screen.getByRole('button', { name: 'Reconnect' })).toBeTruthy();

    await act(async () => {
      novnc.instances[0].fire('connect');
    });
    expect(screen.queryByRole('button', { name: 'Reconnect' })).toBeNull();

    // A dropped connection brings it back, and clicking it opens a *new* viewer.
    await act(async () => {
      novnc.instances[0].fire('disconnect');
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Reconnect' }));
    });
    await waitFor(() => expect(novnc.instances).toHaveLength(2));
    expect(novnc.instances[0].disconnected).toBe(true);
    expect(novnc.instances[1].url).toBe(`ws://127.0.0.1:8080/ws/vnc?session_id=${SESSION}`);
  });

  it('reports the connection state from the noVNC events', async () => {
    render(<DesktopModal client={fakeClient(AVAILABLE)} sessionId="sess-1" onClose={() => {}} />);
    await waitFor(() => expect(novnc.instances).toHaveLength(1));
    const status = () => document.querySelector('.desktop__status').textContent;
    expect(status()).toContain('Connecting to the desktop');
    expect(status()).toContain(':0');

    await act(async () => {
      novnc.instances[0].fire('connect');
    });
    expect(status()).toContain('Connected');
    expect(document.querySelector('.desktop__screen').dataset.state).toBe('connected');

    // A refusal surfaces the reason the handshake gave.
    await act(async () => {
      novnc.instances[0].fire('disconnect', { reason: 'the desktop is not running' });
    });
    expect(screen.getByRole('alert').textContent).toContain('the desktop is not running');
  });

  it('maximizes to fill the browser region and restores from the top bar', async () => {
    render(<DesktopModal client={fakeClient(AVAILABLE)} sessionId="sess-1" onClose={() => {}} />);
    await waitFor(() => expect(novnc.instances).toHaveLength(1));

    const modal = document.querySelector('.modal--desktop');
    const button = screen.getByRole('button', { name: 'Maximize the desktop view' });
    expect(modal.className).not.toContain('modal--desktop--maximized');
    expect(button.getAttribute('aria-pressed')).toBe('false');

    fireEvent.click(button);
    // The class is what makes it edge-to-edge; the same viewer keeps painting.
    expect(document.querySelector('.modal--desktop').className).toContain('modal--desktop--maximized');
    const restore = screen.getByRole('button', { name: 'Restore the desktop view' });
    expect(restore.getAttribute('aria-pressed')).toBe('true');
    expect(novnc.instances).toHaveLength(1, 'maximizing must not rebuild the viewer');
    // The footer steps aside so only the top bar is left.
    expect(document.querySelector('.modal__footer')).toBeNull();

    fireEvent.click(restore);
    expect(document.querySelector('.modal--desktop').className).not.toContain('modal--desktop--maximized');
    expect(document.querySelector('.modal__footer')).not.toBeNull();
  });

  it('Escape restores the maximized view instead of closing it', async () => {
    // In the maximized view the way back to the interface must not be "close the viewer".
    const onClose = vi.fn();
    render(<DesktopModal client={fakeClient(AVAILABLE)} sessionId="sess-1" onClose={onClose} />);
    await waitFor(() => expect(novnc.instances).toHaveLength(1));

    fireEvent.click(screen.getByRole('button', { name: 'Maximize the desktop view' }));
    await act(async () => {
      fireEvent.keyDown(window, { key: 'Escape' });
    });
    expect(onClose).not.toHaveBeenCalled();
    expect(document.querySelector('.modal--desktop').className).not.toContain('modal--desktop--maximized');

    // …and once windowed again, Escape closes as it always did.
    await act(async () => {
      fireEvent.keyDown(window, { key: 'Escape' });
    });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('opens view-only, so watching the screen cannot change it', async () => {
    // A viewer is a window onto someone else's screen: a stray click or keystroke must not
    // reach the desktop until the operator asks for it.
    render(<DesktopModal client={fakeClient(AVAILABLE)} sessionId="sess-1" onClose={() => {}} />);
    await waitFor(() => expect(novnc.instances).toHaveLength(1));
    expect(novnc.instances[0].viewOnly).toBe(true);

    const toggle = screen.getByRole('button', { name: 'Enable mouse and keyboard control' });
    expect(toggle.getAttribute('aria-pressed')).toBe('false');
    expect(toggle.textContent).toBe('View only');

    // The setting is in place before the handshake completes, not applied on connect.
    await act(async () => {
      novnc.instances[0].fire('connect');
    });
    expect(novnc.instances[0].viewOnly).toBe(true);
  });

  it('hands the mouse and keyboard over only when the toggle is pressed', async () => {
    render(<DesktopModal client={fakeClient(AVAILABLE)} sessionId="sess-1" onClose={() => {}} />);
    await waitFor(() => expect(novnc.instances).toHaveLength(1));
    await act(async () => {
      novnc.instances[0].fire('connect');
    });

    fireEvent.click(screen.getByRole('button', { name: 'Enable mouse and keyboard control' }));
    expect(novnc.instances[0].viewOnly).toBe(false);
    const on = screen.getByRole('button', { name: 'Disable mouse and keyboard control' });
    expect(on.getAttribute('aria-pressed')).toBe('true');
    expect(on.textContent).toBe('Controls on');
    // Handing over input must not rebuild the viewer: the framebuffer stays.
    expect(novnc.instances).toHaveLength(1);

    // …and it is a toggle, so the operator can take it back.
    fireEvent.click(on);
    expect(novnc.instances[0].viewOnly).toBe(true);
    expect(screen.getByRole('button', { name: 'Enable mouse and keyboard control' }).textContent).toBe('View only');
  });

  it('keeps the chosen control mode across a reconnect', async () => {
    render(<DesktopModal client={fakeClient(AVAILABLE)} sessionId="sess-1" onClose={() => {}} />);
    await waitFor(() => expect(novnc.instances).toHaveLength(1));

    fireEvent.click(screen.getByRole('button', { name: 'Enable mouse and keyboard control' }));
    await act(async () => {
      novnc.instances[0].fire('disconnect', { reason: 'the bridge dropped' });
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Reconnect' }));
    });
    await waitFor(() => expect(novnc.instances).toHaveLength(2));
    // The fresh viewer is built in the mode the operator chose, not back in view-only.
    expect(novnc.instances[1].viewOnly).toBe(false);
  });

  it('gives Escape back to the desktop once the controls are on', async () => {
    // While view-only the keyboard is the app's, so Escape still closes (and restores).
    // Once the operator takes control, the keyboard is the *desktop's*: Escape belongs to
    // it, and the bar's Restore / × are the way out.
    const onClose = vi.fn();
    render(<DesktopModal client={fakeClient(AVAILABLE)} sessionId="sess-1" onClose={onClose} />);
    await waitFor(() => expect(novnc.instances).toHaveLength(1));

    fireEvent.click(screen.getByRole('button', { name: 'Enable mouse and keyboard control' }));
    await act(async () => {
      fireEvent.keyDown(window, { key: 'Escape' });
    });
    expect(onClose).not.toHaveBeenCalled();
    expect(document.querySelector('.modal--desktop')).toBeTruthy();

    // Back to view-only, Escape is the app's shortcut again.
    fireEvent.click(screen.getByRole('button', { name: 'Disable mouse and keyboard control' }));
    await act(async () => {
      fireEvent.keyDown(window, { key: 'Escape' });
    });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('closes on Escape and on the scrim', async () => {
    const onClose = vi.fn();
    render(<DesktopModal client={fakeClient(AVAILABLE)} sessionId="sess-1" onClose={onClose} />);
    await waitFor(() => expect(novnc.instances).toHaveLength(1));

    await act(async () => {
      fireEvent.keyDown(window, { key: 'Escape' });
    });
    expect(onClose).toHaveBeenCalledTimes(1);

    fireEvent.click(document.querySelector('.desktop__scrim'));
    expect(onClose).toHaveBeenCalledTimes(2);
  });
});
