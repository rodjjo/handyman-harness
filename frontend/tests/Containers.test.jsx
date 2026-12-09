// The **Containers** tab (`specs/feature-sandboxed-containers.md` §8.3): the containers of the selected
// session's workspace, and the harness's image store.
//
// The shape is the operator's ask — *"the containers are on a scrollable list, outside the list at the top
// button to stop and remove the selected container of the workspace"* — so what the tests pin is exactly
// that: the list is the only thing in the scrolling body, the toolbar (with Stop and Remove) is **outside**
// it, a click selects a row, and the buttons act on the selection. Plus what the row shows, the log opening
// for the selected container, the backend's own sentence where the list would be, and the poll that keeps a
// container the agent started from being invisible here.

import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/react';
import ContainersPanel from '../src/ContainersPanel.jsx';
import { HarnessClient } from '../src/client.js';

const CONTAINER = {
  id: 'a'.repeat(64),
  name: 'web',
  image: 'sha256:' + 'b'.repeat(64),
  state: 'running',
  status: 'Running',
  command: ['sh', '-c', 'echo hi; sleep 30'],
  session: 'e1215665-f439-4b8d-a4eb-29d344996ca8',
  created: new Date(Date.now() - 5000).toISOString(),
  started_at: new Date(Date.now() - 4000).toISOString(),
  finished_at: null,
  exit: null,
  volumes: ['data'],
  address: '10.177.0.16/16',
};

const STOPPED = { ...CONTAINER, id: 'c'.repeat(64), name: 'batch', state: 'exited', address: null, volumes: [] };

const IMAGE = {
  id: 'sha256:' + 'd'.repeat(64),
  name: 'docker.io/library/alpine:3.20',
  tags: ['docker.io/library/alpine:3.20'],
  size: 3630321,
  platform: 'linux/amd64',
};

afterEach(cleanup);

/// A client with what the panel uses, overridable per test.
function fakeClient(overrides = {}) {
  return {
    subscribe: () => () => {},
    getContainers: () => [],
    getContainersError: () => '',
    getContainerImages: () => [],
    // What the workspace may do, as the listing answers it: by default the tests are about an image
    // administrator that may run the image they use, and each case that is about a **grant** overrides it.
    getContainerWorkspace: () => ({ enabled: true, imageAdmin: true, allowed: new Set([IMAGE.id]) }),
    loadContainers: vi.fn(async () => []),
    loadContainerImages: vi.fn(async () => []),
    loadContainerLogs: vi.fn(async () => ({ logs: 'hello\n', error: '' })),
    stopContainer: vi.fn(async () => ({ status: 'ok' })),
    removeContainer: vi.fn(async () => ({ status: 'ok', removed: CONTAINER.id })),
    pullContainerImage: vi.fn(async () => ({ status: 'ok' })),
    removeContainerImage: vi.fn(async () => ({ status: 'ok' })),
    ...overrides,
  };
}

/// Select a row and press a toolbar action, answering the confirmation it opens.
async function chooseAndAct(rowName, action) {
  fireEvent.click(screen.getByRole('button', { name: new RegExp(rowName) }));
  fireEvent.click(screen.getByLabelText(action));
  const accept = await screen.findByRole('button', { name: /^(Stop|Remove)$/ });
  fireEvent.click(accept);
}

describe('ContainersPanel', () => {
  it('is a scrollable list inside, with the toolbar outside it', () => {
    // The operator's ask, as a DOM fact a test can hold: the list scrolls, the buttons do not.
    const client = fakeClient({ getContainers: () => [CONTAINER, STOPPED] });
    const { container } = render(<ContainersPanel client={client} sessionId="s1" />);

    const body = container.querySelector('.containers__body');
    const toolbar = screen.getByRole('toolbar', { name: 'Containers actions' });
    const list = screen.getByRole('list', { name: 'Containers' });
    expect(toolbar.closest('.containers__body')).toBeNull();
    expect(list.closest('.containers__body')).toBe(body);
    expect(screen.getByLabelText('Stop the selected container')).toBeTruthy();
    expect(screen.getByLabelText('Remove the selected container')).toBeTruthy();
  });

  it('lists the workspace containers with their state, command and address', async () => {
    const client = fakeClient({ getContainers: () => [CONTAINER, STOPPED] });
    render(<ContainersPanel client={client} sessionId="s1" />);

    expect(await screen.findByText('web')).toBeTruthy();
    expect(screen.getByText('batch')).toBeTruthy();
    // The state is a chip whose accessible name says it, and the meta line carries the command, the
    // address and the age.
    expect(screen.getByLabelText('state: running')).toBeTruthy();
    expect(screen.getByLabelText('state: exited')).toBeTruthy();
    expect(screen.getByText(/sh -c echo hi; sleep 30 · 10\.177\.0\.16\/16/)).toBeTruthy();
    expect(screen.getByText('1 of 2 containers running')).toBeTruthy();
    expect(client.loadContainers).toHaveBeenCalledWith('s1');
  });

  it('stops the selected container, and only offers Stop while it runs', async () => {
    const client = fakeClient({ getContainers: () => [CONTAINER, STOPPED] });
    render(<ContainersPanel client={client} sessionId="s1" />);

    // Nothing is selected: the toolbar cannot act on nothing.
    expect(screen.getByLabelText('Stop the selected container').disabled).toBe(true);
    expect(screen.getByLabelText('Remove the selected container').disabled).toBe(true);

    // A container that already exited has nothing to stop: the prompt never opens.
    fireEvent.click(screen.getByRole('button', { name: /batch/ }));
    expect(screen.getByLabelText('Stop the selected container').disabled).toBe(true);
    expect(client.stopContainer).not.toHaveBeenCalled();

    await chooseAndAct('web', 'Stop the selected container');
    await waitFor(() => expect(client.stopContainer).toHaveBeenCalledWith('s1', CONTAINER.id));
  });

  it('removes the selected container after asking, and names it in the prompt', async () => {
    const client = fakeClient({ getContainers: () => [CONTAINER] });
    render(<ContainersPanel client={client} sessionId="s1" />);

    fireEvent.click(screen.getByRole('button', { name: /web/ }));
    fireEvent.click(screen.getByLabelText('Remove the selected container'));
    const prompt = await screen.findByRole('dialog', { name: 'Remove web?' });
    expect(prompt.textContent).toContain('data');
    fireEvent.click(screen.getByRole('button', { name: 'Remove' }));

    await waitFor(() => expect(client.removeContainer).toHaveBeenCalledWith('s1', CONTAINER.id));
  });

  it('shows the selected container’s log, and hides it again', async () => {
    const client = fakeClient({ getContainers: () => [CONTAINER] });
    render(<ContainersPanel client={client} sessionId="s1" />);

    fireEvent.click(await screen.findByRole('button', { name: /web/ }));
    fireEvent.click(screen.getByLabelText('Show the log'));
    await waitFor(() => expect(screen.getByText('hello')).toBeTruthy());
    expect(client.loadContainerLogs).toHaveBeenCalledWith('s1', CONTAINER.id, {});

    fireEvent.click(screen.getByLabelText('Hide the log'));
    expect(screen.queryByText('hello')).toBeNull();
  });

  it('shows the backend sentence where the list would be', async () => {
    // A workspace with the switch off is not "no containers": the panel shows the switch's own sentence,
    // which is what the backend answered.
    const client = fakeClient({
      getContainersError: () => 'this workspace cannot use containers: the containers switch is off for it',
    });
    render(<ContainersPanel client={client} sessionId="s1" />);
    expect(await screen.findByText(/containers switch is off/)).toBeTruthy();
  });

  it('pulls into the store, removes the selected image, and shows the refusal', async () => {
    const client = fakeClient({
      getContainerImages: () => [IMAGE],
      loadContainerImages: vi.fn(async () => [IMAGE]),
      pullContainerImage: vi.fn(async () => ({
        status: 'error',
        error: 'a workspace cannot pull images, so ask the operator',
      })),
    });
    render(<ContainersPanel client={client} sessionId="s1" />);

    // The Images half is its own sub-tab, with the same shape: toolbar outside, list inside.
    fireEvent.click(screen.getByRole('tab', { name: /Images/ }));
    const toolbar = screen.getByRole('toolbar', { name: 'Images actions' });
    expect(toolbar.closest('.containers__body')).toBeNull();
    expect(await screen.findByText('docker.io/library/alpine:3.20')).toBeTruthy();
    expect(screen.getByLabelText('Remove the selected image').disabled).toBe(true);

    fireEvent.change(screen.getByLabelText('Image to pull'), { target: { value: 'busybox:latest' } });
    fireEvent.click(screen.getByRole('button', { name: /Pull/ }));
    await waitFor(() => expect(client.pullContainerImage).toHaveBeenCalledWith('s1', 'busybox:latest'));
    expect(await screen.findByText(/cannot pull images/)).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: /docker\.io\/library\/alpine/ }));
    fireEvent.click(screen.getByLabelText('Remove the selected image'));
    const prompt = await screen.findByRole('dialog', { name: /Remove docker\.io\/library\/alpine:3\.20\?/ });
    expect(prompt.textContent).toContain('shared store');
    fireEvent.click(screen.getByRole('button', { name: 'Remove' }));
    await waitFor(() => expect(client.removeContainerImage).toHaveBeenCalledWith('s1', IMAGE.id));
  });

  it('offers no store verbs to a workspace that is not an image administrator', async () => {
    // The operator's ask: *"a button to remove images at the front and inputs to pull images at the front
    // should not appear for workspace that are not allowed to pull images or remove them"*. The grant is
    // the image-administrator switch, and without it the tab says where the power lives instead of showing
    // controls that could only refuse.
    const client = fakeClient({
      getContainerImages: () => [IMAGE],
      loadContainerImages: vi.fn(async () => [IMAGE]),
      getContainerWorkspace: () => ({ enabled: true, imageAdmin: false, allowed: new Set([IMAGE.id]) }),
    });
    render(<ContainersPanel client={client} sessionId="s1" />);
    fireEvent.click(screen.getByRole('tab', { name: /Images/ }));

    expect(await screen.findByText('docker.io/library/alpine:3.20')).toBeTruthy();
    expect(screen.queryByLabelText('Image to pull')).toBeNull();
    expect(screen.queryByRole('button', { name: /Pull/ })).toBeNull();
    expect(screen.queryByLabelText('Remove the selected image')).toBeNull();
    // …and the reason is on screen, naming the switch the operator would turn on.
    expect(screen.getByText(/image-administrator/)).toBeTruthy();
    // The container half is untouched: this switch is about the **store**, not about running containers.
    expect(screen.getByRole('tab', { name: /Containers/ })).toBeTruthy();
  });

  it('shows an image the workspace may not run as a dimmed, unselectable row', async () => {
    const other = { ...IMAGE, id: 'sha256:' + 'e'.repeat(64), name: 'docker.io/library/busybox:latest' };
    const client = fakeClient({
      getContainerImages: () => [IMAGE, other],
      loadContainerImages: vi.fn(async () => [IMAGE, other]),
      // Only the first image is on this workspace's allow list.
      getContainerWorkspace: () => ({ enabled: true, imageAdmin: true, allowed: new Set([IMAGE.id]) }),
    });
    render(<ContainersPanel client={client} sessionId="s1" />);
    fireEvent.click(screen.getByRole('tab', { name: /Images/ }));

    const allowed = await screen.findByRole('button', { name: /docker\.io\/library\/alpine/ });
    const refused = screen.getByRole('button', { name: /docker\.io\/library\/busybox/ });
    expect(allowed.className).not.toContain('not-allowed');
    expect(refused.className).toContain('containers__row--not-allowed');
    expect(refused.getAttribute('aria-disabled')).toBe('true');
    expect(refused.getAttribute('title')).toMatch(/not allowed in this workspace/);
    expect(refused.textContent).toContain('not allowed');

    // Clicking it selects nothing: the Remove button (which this workspace does have) stays disabled.
    expect(screen.getByLabelText('Remove the selected image').disabled).toBe(true);
    fireEvent.click(refused);
    expect(screen.getByLabelText('Remove the selected image').disabled).toBe(true);
    // The allowed one is selectable, which is what makes the difference mean something.
    fireEvent.click(allowed);
    expect(screen.getByLabelText('Remove the selected image').disabled).toBe(false);
  });

  it('says a session is needed, and polls while it is on screen', async () => {
    vi.useFakeTimers();
    try {
      const client = fakeClient();
      const { unmount } = render(<ContainersPanel client={client} sessionId="s1" />);
      // The first read is immediate; a container the agent starts has to appear without a reload, so the
      // list is read again on the interval (the machines' tab does the same, for the same reason).
      expect(client.loadContainers).toHaveBeenCalledTimes(1);
      vi.advanceTimersByTime(2100);
      expect(client.loadContainers).toHaveBeenCalledTimes(2);
      unmount();

      render(<ContainersPanel client={client} sessionId="" />);
      expect(screen.getByText(/Select a session/)).toBeTruthy();
      expect(client.loadContainers).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });
});

/// The client's own answers, which the panel and the notebook's tab list both read: a helper that read the
/// wrong field would silently hide a tab or a button for the wrong workspace (which is exactly what the
/// first version of `containersEnabledForSession` did — a session's state names its workspace
/// `workspaceId`, not `workspace`).
describe('HarnessClient container grants', () => {
  const clientWith = (workspaces, sessions) => {
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => ({}) }),
      WebSocketImpl: class { constructor() { this.readyState = 0; } send() {} close() {} },
    });
    client._workspaces = workspaces;
    for (const session of sessions) client._putSession(session);
    return client;
  };

  it('answers whether the workspace of a session runs containers, from the workspace record', () => {
    const client = clientWith(
      [
        { id: 'ws-on', name: 'boxes', containers: true },
        { id: 'ws-off', name: 'plain', containers: false },
      ],
      [
        { id: 's1', name: 'one', workspace: 'ws-on' },
        { id: 's2', name: 'two', workspace: 'ws-off' },
      ],
    );
    expect(client.containersEnabledForSession('s1')).toBe(true);
    expect(client.containersEnabledForSession('s2')).toBe(false);
    // A session the client does not know, and one whose workspace is gone, are both "no tab".
    expect(client.containersEnabledForSession('nope')).toBe(false);
    const orphan = clientWith([], [{ id: 's3', name: 'three', workspace: 'ws-gone' }]);
    expect(orphan.containersEnabledForSession('s3')).toBe(false);
  });

  it('remembers what the listing said the workspace may do', async () => {
    const client = new HarnessClient({
      fetchImpl: async () => ({
        ok: true,
        json: async () => ({
          status: 'ok',
          enabled: true,
          image_admin: true,
          allowed_images: ['sha256:aa'],
          containers: [],
        }),
      }),
      WebSocketImpl: class { constructor() { this.readyState = 0; } send() {} close() {} },
    });
    await client.loadContainers('s1');
    const grants = client.getContainerWorkspace();
    expect(grants.enabled).toBe(true);
    expect(grants.imageAdmin).toBe(true);
    expect([...grants.allowed]).toEqual(['sha256:aa']);

    // Nothing read yet: no grant at all, which is the safe direction for a control.
    const fresh = clientWith([], []);
    expect(fresh.getContainerWorkspace()).toEqual({ enabled: false, imageAdmin: false, allowed: new Set() });
  });
});
