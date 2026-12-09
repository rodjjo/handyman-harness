import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor, act, within } from '@testing-library/react';

/// noVNC is a third-party browser client whose job is to render a framebuffer, so it is mocked here
/// exactly as the desktop viewer's test mocks it — but the interesting part for a VM is that it is
/// handed the **socket** (so the pane can ask the relay for control) rather than a URL.
const novnc = vi.hoisted(() => ({ instances: [] }));

vi.mock('@novnc/novnc', () => ({
  default: class FakeRFB {
    constructor(target, socket) {
      this.target = target;
      this.socket = socket;
      this.handlers = {};
      this.disconnected = false;
      // NoVNC builds its own canvas inside the element it is given (focusable, `tabindex="-1"`) and the
      // keyboard listeners live on **it** — so the fake gives the tests the same shape to focus.
      this.canvas = document.createElement('canvas');
      this.canvas.tabIndex = -1;
      target.appendChild(this.canvas);
      novnc.instances.push(this);
    }
    addEventListener(name, handler) {
      (this.handlers[name] = this.handlers[name] || []).push(handler);
    }
    disconnect() {
      this.disconnected = true;
    }
    focus() {
      this.focused = true;
    }
    fire(name, detail) {
      (this.handlers[name] || []).forEach((handler) => handler({ detail }));
    }
  },
}));
import VmModal, { failureOutput, failureReason, formatBytes, formatPorts, vmMedia } from '../src/VmModal.jsx';
import Notebook from '../src/Notebook.jsx';
import { HarnessClient } from '../src/client.js';

/**
 * The VM manager: the workspace's machines, the console's view-only gate, the state-changing
 * actions, the run-or-create front door, and the Tool box buttons that open it.
 *
 * The console is a **terminal** (`VmConsole.jsx`, `xterm.js`), bound to the websocket relay when one
 * opens and to `GET /api/vms/{id}/console` polling when one does not — both are pinned here, along
 * with the view-only gate that keeps a stray keystroke out of a guest an agent is working in. Every
 * action goes through the frozen contract of `specs/qemu-vms-specs.md` §2.2.
 */

const SESSION = 'sess-1';
const GiB = 1024 ** 3;

const DEBIAN = {
  id: 'vm-1',
  name: 'debian',
  state: 'running',
  arch: 'x86_64',
  tpm: true,
  share: null,
  image: 'debian-13-base',
  installer: null,
  install: null,
  memory_mb: 2048,
  cpus: 2,
  disk_gb: 20,
  accel: 'kvm',
  network: 'socket',
  display: 'vnc',
  ip: '10.177.0.16',
  ip6: 'fe80::5054:ff:feaa:bbcc',
  network_detail: {
    mode: 'socket',
    ip: '10.177.0.16',
    ip6: 'fe80::5054:ff:feaa:bbcc',
    mac: '52:54:00:aa:bb:cc',
    isolation: 'per-workspace',
    relay: {
      frames_in: 5, frames_out: 4, peers_forwarded: 0, dropped_isolation: 0, dropped_ipv6: 0,
      dropped_other: 0, dropped_unreachable: 0, tcp_flows: 1, udp_flows: 0, icmp_replies: 0,
      dropped_busy: 0, inbound_udp: 1, icmp_unavailable: 0, nat_refused: 0, nat_expired: 0,
      v6_frames: 2, icmp6_replies: 0, ra_sent: 1, ns_answered: 1, na_sent: 1, ptb_sent: 0,
      nat: { total: 2, tcp: 1, udp: 1, outbound: 1, inbound: 1, packets: 5, bytes: 53, expired: 0, refused: 0 },
    },
    ports: [],
  },
  ports: [{ host: 8080, to: 80, proto: 'tcp', state: 'open' }],
  disk_bytes: 20 * GiB,
  error: null,
};

/// The failure note the manager keeps: the process's exit, then the machine's own last words. Taken
/// from the machine this really happened to — an Ubuntu mini ISO whose media path was relative.
const FAILED_ERROR =
  'the machine exited with exit status: 1; the last output was: qemu-system-x86_64: -drive ' +
  "file=temp/harness-db/vm-images/ubuntu-24-04-mini/media.iso,media=cdrom,readonly=on,format=raw: " +
  "Could not open 'temp/harness-db/vm-images/ubuntu-24-04-mini/media.iso': No such file or directory";

const FAILED = {
  id: 'vm-3',
  name: 'ubuntu-24-04-mini',
  state: 'failed',
  arch: 'x86_64',
  tpm: false,
  image: null,
  installer: 'ubuntu-24-04-mini',
  install: 'installing',
  memory_mb: 1024,
  cpus: 1,
  disk_gb: 8,
  accel: 'kvm',
  network: 'socket',
  display: 'serial',
  ip: null,
  ip6: null,
  network_detail: null,
  ports: [],
  disk_bytes: 192 * 1024,
  error: FAILED_ERROR,
};

const ALPINE = {
  id: 'vm-2',
  name: 'alpine',
  state: 'stopped',
  arch: 'x86_64',
  tpm: false,
  share: 'share/project-x',
  image: null,
  installer: 'alpine-virt.iso',
  install: 'pending',
  memory_mb: 1024,
  cpus: 1,
  disk_gb: 4,
  accel: 'tcg',
  network: 'socket',
  display: 'serial',
  ip: null,
  ip6: null,
  network_detail: null,
  ports: [{ host: '127.0.0.1:2222', to: 22, proto: 'tcp', state: 'pending' }],
  disk_bytes: 0,
  error: null,
};

const IMAGES = {
  status: 'ok',
  images: [
    { id: 'base-1', name: 'debian-13-base', kind: 'base', arch: 'x86_64', machine: 'q35', format: 'qcow2', size: 3 * GiB, virtual_size: 20 * GiB, sha256: 'a'.repeat(64), firmware: null, boot: null, in_use_by: ['debian'], notes: null },
    { id: 'iso-1', name: 'alpine-virt.iso', kind: 'installer', arch: 'x86_64', machine: 'q35', format: 'raw', size: 200 * 1024 ** 2, virtual_size: null, sha256: 'b'.repeat(64), firmware: null, boot: null, in_use_by: [], notes: null },
  ],
};

const RECIPES = {
  status: 'ok',
  recipes: [
    {
      id: 'debian-13-amd64-netinst',
      name: 'Debian 13 netinst',
      arch: 'x86_64',
      machine: 'q35',
      summary: 'a serial netinst',
      installed_from: 'installer: debian-13-amd64-netinst',
      media: { installer: 'debian-13-amd64-netinst' },
      memory_mb: 2048,
      cpus: 2,
      disk_gb: 20,
      display: 'serial',
      missing_media: [],
    },
  ],
};

function fakeSocket() {
  return {
    sent: [],
    closed: false,
    send(text) {
      this.sent.push(text);
    },
    close() {
      this.closed = true;
    },
  };
}

function fakeClient(overrides = {}) {
  // `tpm: true` is this host having `swtpm` (§3.7): the field is offered, and the reason is empty.
  const status = {
    status: 'ok',
    workspace: true,
    available: true,
    reason: null,
    vms: [DEBIAN, ALPINE],
    tpm: true,
    tpm_reason: '',
  };
  return {
    subscribe: () => () => {},
    getVms: () => status,
    loadVms: vi.fn(async () => status),
    getVmImages: () => IMAGES,
    loadVmImages: vi.fn(async () => IMAGES),
    loadVmRecipes: vi.fn(async () => RECIPES),
    vmSocketUrl: (sessionId, vmId) => `ws://127.0.0.1:8080/ws/vm?session_id=${sessionId}&vm=${vmId}`,
    openVmSocket: vi.fn(() => fakeSocket()),
    vmScreenSocketUrl: (sessionId, vmId) => `ws://127.0.0.1:8080/ws/vm-vnc?session_id=${sessionId}&vm=${vmId}`,
    openVmScreenSocket: vi.fn(() => fakeSocket()),
    vmScreenshotUrl: (sessionId, vmId) => `http://127.0.0.1:8080/api/vms/${vmId}/screenshot?session_id=${sessionId}`,
    // Both panes are in use unless a test says otherwise: it is the *guest's* answer (`§3.6`), and
    // the tests that care about the gate override it.
    getVmScreen: vi.fn(async () => ({
      status: 'ok', available: true, reason: null, console: { available: true, reason: null },
    })),
    readVmConsole: vi.fn(async () => ({ status: 'ok', cursor: 0, data: 'serial boot\n', truncated: false })),
    writeVmConsole: vi.fn(async () => ({ status: 'ok', written: 5 })),
    startVm: vi.fn(async () => ({ status: 'ok', vm: { ...ALPINE, state: 'running' } })),
    stopVm: vi.fn(async () => ({ status: 'ok', vm: { ...DEBIAN, state: 'stopped' } })),
    resetVm: vi.fn(async () => ({ status: 'ok', vm: DEBIAN })),
    deleteVm: vi.fn(async () => ({ status: 'ok' })),
    createVmDisk: vi.fn(async () => ({ status: 'ok', vm: { ...ALPINE, disk_bytes: 40 * GiB } })),
    createVm: vi.fn(async () => ({ status: 'ok', vm: { ...ALPINE, id: 'vm-3', name: 'fresh' } })),
    updateVm: vi.fn(async (sessionId, vmId, changes) => ({ status: 'ok', vm: { ...DEBIAN, id: vmId, ...changes } })),
    ...overrides,
  };
}

/// The `<li>` for a machine. The name also appears in the header (as the selected machine's
/// title), so a plain `getByText` would be ambiguous: take the one inside a row.
/// The console is the **second** tab of a graphical machine (`display: vnc`): bring it forward before
/// driving it. A serial machine has only the console, where this is a no-op.
function showConsole() {
  const tab = screen.queryByRole('tab', { name: 'Console' });
  if (tab && tab.getAttribute('aria-selected') !== 'true') fireEvent.click(tab);
}

/// The terminal parses and renders on its own schedule: let it.
async function settle() {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 30));
  });
}

/// What the console pane has drawn, which is what the operator reads.
function drawn() {
  return document.querySelector('.vm__terminal-surface')?.textContent ?? '';
}

function rowFor(name) {
  return screen
    .getAllByText(name)
    .map((node) => node.closest('.vm__row'))
    .find(Boolean);
}

afterEach(cleanup);

describe('VmModal helpers', () => {
  it('formats a disk and a port list as a person reads them', () => {
    expect(formatBytes(20 * GiB)).toBe('20 GiB');
    expect(formatBytes(0)).toBe('—');
    expect(formatPorts([{ host: 8080, to: 80, proto: 'tcp', state: 'open' }])).toBe('8080→80/tcp (open)');
    expect(formatPorts([])).toBe('no ports');
    expect(vmMedia(DEBIAN)).toBe('debian-13-base');
    expect(vmMedia(ALPINE)).toBe('alpine-virt.iso');
    expect(vmMedia({})).toBe('no media');
    // §1.4: a machine that names a workspace image installs from *that*, whatever the recipe picked.
    expect(
      vmMedia({ installer_path: 'isos/autoinstall.iso', installer: 'debian-netinst', image: 'debian-13-base' }),
    ).toBe('isos/autoinstall.iso');
  });

  it('splits a failure note into the reason and the machine’s own log', () => {
    expect(failureReason(FAILED_ERROR)).toBe('the machine exited with exit status: 1');
    expect(failureOutput(FAILED_ERROR)).toContain("Could not open 'temp/harness-db/vm-images/ubuntu-24-04-mini/media.iso'");
    expect(failureOutput(FAILED_ERROR)).not.toContain('the last output was');
    // A note with no log tail is all reason; an absent one is nothing at all.
    expect(failureReason('the machine could not start')).toBe('the machine could not start');
    expect(failureOutput('the machine could not start')).toBe('');
    expect(failureReason(null)).toBe('');
  });
});

describe('VmModal', () => {
  it('lists the machines with their specs and state', async () => {
    render(<VmModal client={fakeClient()} sessionId={SESSION} onClose={vi.fn()} />);

    await screen.findByText('debian-13-base');
    const row = rowFor('debian');
    const text = row.textContent;
    expect(text).toContain('debian-13-base');
    expect(text).toContain('running');
    expect(text).toContain('kvm');
    expect(text).toContain('socket');
    expect(text).toContain('10.177.0.16');
    expect(text).toContain('fe80::5054:ff:feaa:bbcc');
    expect(text).toContain('8080→80/tcp (open)');
    expect(text).toContain('20 GiB');
    // The selected machine's network line: the NAT table's summary and the IPv6 counters (§4.7, §4.10).
    const network = document.querySelector('.vm__network');
    expect(network).toBeTruthy();
    expect(network.textContent).toContain('nat 2 (tcp 1/udp 1, in 1/out 1, 5 pkts/53 B)');
    expect(network.textContent).toContain('v6 ra 1/ns 1/na 1/ptb 0');
    // The header is the selected machine's: the first row until the operator picks another.
    expect(screen.getByRole('heading', { name: 'debian' })).toBeTruthy();
  });

  it('opens a graphical machine on its Screen, with the console one tab away', async () => {
    const client = fakeClient();
    // Reset before rendering: the dialog opens on the screen, so the viewer exists as soon as the
    // machine list does.
    novnc.instances = [];
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');

    // The selected machine (debian) is `display: vnc`: **Screen is the first tab and what the dialog
    // opens on**, and the console is the tab beside it — a graphical guest keeps its serial line one
    // click away rather than losing it.
    const viewTabs = within(screen.getByRole('tablist', { name: 'Machine view' }));
    expect(viewTabs.getAllByRole('tab').map((tab) => tab.textContent)).toEqual(['Screen', 'Console']);
    expect(screen.getByRole('tab', { name: 'Screen' }).getAttribute('aria-selected')).toBe('true');
    // The tty's input belongs to the tty's pane: under the screen there is nowhere to type into a
    // console the operator is not looking at.
    expect(screen.queryByLabelText('Console input')).toBeNull();
    await waitFor(() => expect(novnc.instances).toHaveLength(1));
    const viewer = novnc.instances[0];
    expect(viewer.target.className).toBe('vm__screen-surface');
    // The viewer is handed the machine's own socket, opened through the client's injected constructor.
    expect(client.openVmScreenSocket).toHaveBeenCalledWith(SESSION, 'vm-1');
    expect(viewer.socket).toBe(client.openVmScreenSocket.mock.results[0].value);
    expect(viewer.scaleViewport).toBe(true);
    expect(viewer.viewOnly).toBe(true, 'a viewer starts unable to drive the guest');
    act(() => viewer.fire('connect'));
    await screen.findByText('live screen');
    // The relay is told where the viewer stands the moment the handshake completes — including "not
    // yet", so a re-opened pane can never inherit the last session's answer.
    expect(viewer.socket.sent).toEqual([JSON.stringify({ control: false })]);

    // Taking control is a message to the relay (which enforces it) and a flag noVNC honours.
    fireEvent.click(screen.getByRole('button', { name: 'Enable console control' }));
    expect(viewer.viewOnly).toBe(false);
    expect(viewer.socket.sent).toEqual([JSON.stringify({ control: false }), JSON.stringify({ control: true })]);
    // The keyboard is handed over by **focusing the canvas**: noVNC sends a key only while its canvas
    // has focus, and clicking the toggle must be enough — no second click on the screen required.
    expect(document.activeElement).toBe(viewer.canvas, 'the canvas has the keyboard when control is taken');

    // No *Screenshot* button: the operator's own screenshot key captures the window, the agent has
    // `vm_screenshot`, and the third door onto the same PNG was one more thing in the bar. The route
    // itself stays for the tool and the tests below.
    expect(screen.queryByRole('button', { name: 'Screenshot' })).toBeNull();

    // The Console tab is fully available: switching to it closes the screen's connection and shows the
    // tty, and coming back opens a fresh viewer rather than reusing a dead one.
    fireEvent.click(screen.getByRole('tab', { name: 'Console' }));
    expect(viewer.disconnected).toBe(true, 'leaving the screen closes its connection');
    expect(screen.getByLabelText('Console output')).toBeTruthy();
    // The terminal is `xterm.js`, loaded on demand: the label is there as soon as it is.
    expect(await screen.findByLabelText('Console input')).toBeTruthy();
    fireEvent.click(screen.getByRole('tab', { name: 'Screen' }));
    await waitFor(() => expect(novnc.instances).toHaveLength(2));
    const second = novnc.instances[1];
    expect(second.viewOnly).toBe(false, 'control is remembered across the switch');

    // Every machine has a screen now (§6.2), so selecting another one keeps the same two tabs — and
    // when the guest is *not* using its screen, the console is what the pane shows unless the operator
    // asks for the screen.
    fireEvent.click(screen.getByRole('button', { name: 'alpine' }));
    await waitFor(() => expect(second.disconnected).toBe(true, 'the previous screen connection closes with the pane'));
    // The same two tabs, and the console is one click away — which is where the operator of a guest that
    // is not drawing to its display ends up.
    expect(screen.getByRole('tab', { name: 'Screen' })).toBeTruthy();
    fireEvent.click(screen.getByRole('tab', { name: 'Console' }));
    expect(screen.getByLabelText('Console output')).toBeTruthy();
  });

  it('offers only the panes the guest is actually using', async () => {
    // The pane list is the **guest's** answer, not a choice made when the machine was defined
    // (`§3.6`): a system that boots to `ttyS0` gets no Screen tab to click into a black rectangle.
    const client = fakeClient({
      getVmScreen: vi.fn(async () => ({
        status: 'ok',
        available: false,
        reason: 'the guest is not drawing to its display yet',
        console: { available: true, reason: null },
      })),
    });
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');

    await waitFor(() => expect(screen.queryByRole('tab', { name: 'Screen' })).toBeNull());
    // No screen, so no Screenshot button either: it would capture a blank rectangle.
    expect(screen.queryByRole('button', { name: 'Screenshot' })).toBeNull();
    // The console is what is left, and it is what the dialog opens on.
    expect(screen.getByRole('tab', { name: 'Console' }).getAttribute('aria-selected')).toBe('true');
    expect(screen.getByLabelText('Console input')).toBeTruthy();
  });

  it('creates a machine with a shared folder', async () => {
    // §3.8: the create form offers a host directory the guest mounts read-write over 9p, and it rides
    // in the spec. The deployment's share root is the only place it may come from, and there is no
    // default: an empty field means the guest gets no view of the host's files.
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');

    fireEvent.click(screen.getByRole('tab', { name: 'Create a new machine' }));
    await waitFor(() => expect(screen.getByLabelText('Recipe').options.length).toBeGreaterThan(1));
    fireEvent.change(screen.getByLabelText('Machine name'), { target: { value: 'shared' } });
    fireEvent.change(screen.getByLabelText('Recipe'), { target: { value: 'debian-13-amd64-netinst' } });
    fireEvent.change(screen.getByLabelText('Shared folder'), { target: { value: 'project-x' } });
    // The **guest's** keyboard layout (`§3.6.1`): the character typed is placed where the guest keeps it.
    fireEvent.change(screen.getByLabelText('Keyboard layout'), { target: { value: 'pt-br' } });
    fireEvent.click(screen.getByRole('button', { name: 'Create machine' }));
    await waitFor(() =>
      expect(client.createVm).toHaveBeenCalledWith(SESSION, {
        name: 'shared',
        recipe: 'debian-13-amd64-netinst',
        disk_gb: 20,
        memory_mb: 2048,
        cpus: 2,
        share: 'project-x',
        keyboard: 'pt-br',
      }),
    );
  });

  it('says it is creating the machine while the request is in flight', async () => {
    // *"during the vm creation we have no feedback"*: the server makes the machine's disk (and, the
    // first time, reads the base image), so the form says what is happening instead of looking hung.
    let release;
    const pending = new Promise((resolve) => {
      release = resolve;
    });
    const client = fakeClient({
      createVm: vi.fn(async () => {
        await pending;
        return { status: 'ok', vm: { ...ALPINE, id: 'vm-9', name: 'slow' } };
      }),
    });
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');

    fireEvent.click(screen.getByRole('tab', { name: 'Create a new machine' }));
    await waitFor(() => expect(screen.getByLabelText('Recipe').options.length).toBeGreaterThan(1));
    fireEvent.change(screen.getByLabelText('Machine name'), { target: { value: 'slow' } });
    fireEvent.change(screen.getByLabelText('Recipe'), { target: { value: 'debian-13-amd64-netinst' } });
    fireEvent.click(screen.getByRole('button', { name: 'Create machine' }));

    expect(await screen.findByRole('button', { name: 'Creating…' })).toBeTruthy();
    const status = await screen.findByRole('status');
    expect(status.textContent).toContain('slow');
    expect(status.textContent).toMatch(/overlaid, never copied/);

    release();
    await waitFor(() => expect(client.createVm).toHaveBeenCalled());
  });

  it('creates a machine that installs from an image in its workspace', async () => {
    // §1.4: the medium may be a file in the machine's own workspace — what an agent downloaded or
    // generated — and it rides in the create spec, overriding the medium the recipe names.
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');

    fireEvent.click(screen.getByRole('tab', { name: 'Create a new machine' }));
    await waitFor(() => expect(screen.getByLabelText('Recipe').options.length).toBeGreaterThan(1));
    fireEvent.change(screen.getByLabelText('Machine name'), { target: { value: 'custom' } });
    fireEvent.change(screen.getByLabelText('Recipe'), { target: { value: 'debian-13-amd64-netinst' } });
    fireEvent.change(screen.getByLabelText('Installation image'), {
      target: { value: ' isos/autoinstall.iso ' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Create machine' }));
    await waitFor(() =>
      expect(client.createVm).toHaveBeenCalledWith(
        SESSION,
        expect.objectContaining({ name: 'custom', installer_path: 'isos/autoinstall.iso' }),
      ),
    );
  });

  it('shows the workspace image a machine installs from, and clears it when emptied', async () => {
    // The row says what the machine will actually attach (the workspace file wins over the recipe's
    // medium), the panel is prefilled with it, and emptying the field clears it — the API reads an
    // empty value as "clear", so the recipe's medium is used again.
    const custom = { ...ALPINE, id: 'vm-9', name: 'custom', installer: null, installer_path: 'isos/autoinstall.iso' };
    const status = {
      status: 'ok', workspace: true, available: true, reason: null, vms: [custom], tpm: true, tpm_reason: '',
    };
    const client = fakeClient({ getVms: () => status, loadVms: vi.fn(async () => status) });
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('isos/autoinstall.iso');

    fireEvent.click(screen.getByRole('button', { name: 'custom' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Edit the machine' }));
    expect(screen.getByLabelText('Installation image to edit').value).toBe('isos/autoinstall.iso');
    fireEvent.change(screen.getByLabelText('Installation image to edit'), { target: { value: '' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() =>
      expect(client.updateVm).toHaveBeenCalledWith(
        SESSION,
        'vm-9',
        expect.objectContaining({ installer_path: '' }),
      ),
    );
  });

  it('creates a machine with published ports, through the mapping table', async () => {
    // §4.3 in the spec's own interface: a **table** with a small modal per mapping (`VmPortsField`,
    // the same editor the settings dialog uses) — not a text field with one mapping per line.
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');

    fireEvent.click(screen.getByRole('tab', { name: 'Create a new machine' }));
    await waitFor(() => expect(screen.getByLabelText('Recipe').options.length).toBeGreaterThan(1));
    fireEvent.change(screen.getByLabelText('Machine name'), { target: { value: 'web' } });
    fireEvent.change(screen.getByLabelText('Recipe'), { target: { value: 'debian-13-amd64-netinst' } });

    // A machine that does not exist yet has no listeners to report, so the table has no State column.
    expect(screen.getByRole('table', { name: 'Ports' })).toBeTruthy();
    expect(screen.queryByRole('columnheader', { name: 'State' })).toBeNull();

    // One mapping through the small modal: the bind address comes up loopback.
    fireEvent.click(screen.getByRole('button', { name: 'Add a port mapping' }));
    expect(await screen.findByRole('dialog', { name: 'Port mapping' })).toBeTruthy();
    expect(screen.getByLabelText('Bind address').value).toBe('127.0.0.1');
    fireEvent.change(screen.getByLabelText('Host port'), { target: { value: '2222' } });
    fireEvent.change(screen.getByLabelText('Guest port'), { target: { value: '22' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save mapping' }));

    // A second one on the network, with the transport chosen from the dropdown.
    fireEvent.click(screen.getByRole('button', { name: 'Add a port mapping' }));
    fireEvent.change(screen.getByLabelText('Bind address'), { target: { value: '0.0.0.0' } });
    fireEvent.change(screen.getByLabelText('Host port'), { target: { value: '8080' } });
    fireEvent.change(screen.getByLabelText('Guest port'), { target: { value: '80' } });
    fireEvent.change(screen.getByLabelText('Protocol'), { target: { value: 'udp' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save mapping' }));

    // The table is the list the operator sees, and the second row is the one just saved (the row's
    // own Edit button names it, so the assertion is about the row and not about how it is printed).
    expect(screen.getByRole('button', { name: 'Edit 0.0.0.0:8080:80/udp' })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Create machine' }));
    await waitFor(() =>
      expect(client.createVm).toHaveBeenCalledWith(SESSION, {
        name: 'web',
        recipe: 'debian-13-amd64-netinst',
        disk_gb: 20,
        memory_mb: 2048,
        cpus: 2,
        ports: ['2222:22', '0.0.0.0:8080:80/udp'],
      }),
    );
  });

  it('edits the published ports of a stopped machine, and clears them', async () => {
    // The panel shows the mappings the machine has, in the field's own spelling, and saving sends the
    // list it now holds. An *untouched* field sends nothing at all — the other edit tests assert the
    // exact request body, and they would fail if it did.
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('alpine-virt.iso');

    fireEvent.click(screen.getByRole('button', { name: 'alpine' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Edit the machine' }));
    expect(screen.getByLabelText('Ports to edit').value).toBe('127.0.0.1:2222:22/tcp');

    fireEvent.change(screen.getByLabelText('Ports to edit'), {
      target: { value: '0.0.0.0:8080:80\n5353:53/udp' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() =>
      expect(client.updateVm).toHaveBeenCalledWith(SESSION, 'vm-2', {
        share: 'share/project-x',
        memory_mb: 1024,
        cpus: 1,
        ports: ['0.0.0.0:8080:80', '5353:53/udp'],
      }),
    );

  });

  it('takes a published port away again by emptying the field', async () => {
    // The API replaces the whole list, so an empty field is an empty list — not "leave them alone"
    // (which is what an untouched field means, and why nothing is sent for one).
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('alpine-virt.iso');

    fireEvent.click(screen.getByRole('button', { name: 'alpine' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Edit the machine' }));
    fireEvent.change(screen.getByLabelText('Ports to edit'), { target: { value: '' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() =>
      expect(client.updateVm).toHaveBeenCalledWith(
        SESSION,
        'vm-2',
        expect.objectContaining({ share: 'share/project-x', ports: [] }),
      ),
    );
  });

  it('edits a stopped machine\'s memory, CPUs and shared folder', async () => {
    // The operator asked to change these three *after* creation. All of them are argv facts, so the
    // dialog offers them on a machine that is not running, prefilled with what it has.
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('alpine-virt.iso');

    fireEvent.click(screen.getByRole('button', { name: 'alpine' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Edit the machine' }));
    expect(screen.getByLabelText('Memory in MB').value).toBe('1024');
    expect(screen.getByLabelText('CPUs').value).toBe('1');
    expect(screen.getByLabelText('Shared folder to edit').value).toBe('share/project-x');
    expect(screen.getByText(/mount -t 9p -o trans=virtio/)).toBeTruthy();

    fireEvent.change(screen.getByLabelText('Memory in MB'), { target: { value: '3072' } });
    fireEvent.change(screen.getByLabelText('CPUs'), { target: { value: '4' } });
    fireEvent.change(screen.getByLabelText('Shared folder to edit'), { target: { value: 'project-y' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() =>
      expect(client.updateVm).toHaveBeenCalledWith(SESSION, 'vm-2', { memory_mb: 3072, cpus: 4, share: 'project-y' }),
    );
  });

  it('takes a shared folder away again, and refuses to edit a running machine', async () => {
    // Clearing sends an empty path, which the API reads as "no share" — never as "share the empty
    // path". And a running machine cannot be edited at all: the panel says why instead of showing
    // fields whose values QEMU has already been launched with.
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('alpine-virt.iso');

    fireEvent.click(screen.getByRole('button', { name: 'alpine' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Edit the machine' }));
    fireEvent.change(screen.getByLabelText('Shared folder to edit'), { target: { value: '' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    // The form saves the three fields it shows: an empty folder is "no share", and the numbers it did
    // not change are written back as they were.
    await waitFor(() =>
      expect(client.updateVm).toHaveBeenCalledWith(SESSION, 'vm-2', { share: '', memory_mb: 1024, cpus: 1 }),
    );

    // `debian` is running: the panel explains, and offers no fields. (Its name matches more than one
    // element in the dialog — the row and the summary — so the row is taken explicitly.)
    fireEvent.click(screen.getAllByRole('button', { name: 'debian' })[0]);
    await waitFor(() => expect(screen.getByText(/Stop the machine before changing its memory/)).toBeTruthy());
    expect(screen.queryByLabelText('Memory in MB')).toBeNull();
    expect(screen.queryByLabelText('Shared folder to edit')).toBeNull();
  });

  it('offers the shared folder as a workspace folder, with no deployment setting to find', async () => {
    // There is no parameter and no host directory to configure: a shared folder is a folder **inside
    // the machine's workspace**, relative to it, created when the machine starts. Empty means the guest
    // sees no host files at all.
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');
    fireEvent.click(screen.getByRole('tab', { name: 'Create a new machine' }));
    await waitFor(() => expect(screen.getByLabelText('Recipe').options.length).toBeGreaterThan(1));

    const field = screen.getByLabelText('Shared folder');
    expect(field.disabled).toBe(false);
    expect(field.value).toBe('');
    // Where the folder is looked up is that field's own explanation, so it rides on the input as its
    // tooltip rather than standing under the form as a paragraph.
    expect(field.getAttribute('title')).toMatch(/folder in this machine.s workspace/);
    expect(field.getAttribute('title')).toMatch(/over 9p/);

    // …and leaving it empty sends no `share` at all (not an empty one): no folder, no share.
    fireEvent.change(screen.getByLabelText('Machine name'), { target: { value: 'plain' } });
    fireEvent.change(screen.getByLabelText('Recipe'), { target: { value: 'debian-13-amd64-netinst' } });
    fireEvent.click(screen.getByRole('button', { name: 'Create machine' }));
    await waitFor(() => expect(client.createVm).toHaveBeenCalled());
    expect(client.createVm.mock.calls[0][1]).not.toHaveProperty('share');
  });

  it('explains its fields through tooltips and gives the form the dialog, not a paragraph column', async () => {
    // The operator's *"remove the explanation labels … any explanation can be tool tip; adjust the
    // dialogs to enjoy the space"*: every field's explanation rides on the control it belongs to, and
    // the form is a grid inside the dialog's width instead of a narrow column under three paragraphs.
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} solo initialMode="create" />);
    await waitFor(() => expect(screen.getByLabelText('Recipe').options.length).toBeGreaterThan(1));
    fireEvent.change(screen.getByLabelText('Recipe'), { target: { value: 'debian-13-amd64-netinst' } });

    // Each explanation is the tooltip of the field that owns it…
    expect(screen.getByLabelText('Installation image').getAttribute('title')).toMatch(/instead of the medium/);
    expect(screen.getByLabelText('Keyboard layout').getAttribute('title')).toMatch(/layout the guest runs/);
    expect(screen.getByLabelText('Shared folder').getAttribute('title')).toMatch(/mounted read-write/);
    expect(screen.getByLabelText('Recipe').getAttribute('title')).toMatch(/carries the architecture/);

    // …and no field is followed by a paragraph saying the same thing again. What is left in the form is
    // state: the chosen recipe's own line, and (elsewhere) a refusal the operator has to be able to read.
    const form = document.querySelector('.vm__new-form');
    const prose = [...form.querySelectorAll('p')].map((node) => node.className);
    expect(prose.filter((name) => name.includes('vm__hint'))).toHaveLength(0);
    expect(form.querySelectorAll('p.vm__form-note')).toHaveLength(1);

    // The form dialog takes the height its fields need while keeping the width its grid fills, instead
    // of standing in the display's 80vh console box.
    const dialog = document.querySelector('.modal--vm');
    expect(dialog.className).toContain('modal--vm--form');
    expect(dialog.className).not.toContain('modal--vm--maximized');
    expect(document.querySelector('.vm__new-form').children.length).toBeGreaterThan(6);
    expect(document.querySelectorAll('.vm__new-form .vm__field--wide').length).toBeGreaterThan(2);
  });

  it('says so when the guest is using neither pane', async () => {
    // A machine that has not reached a bootloader yet: neither pane is a lie, so neither is offered
    // and the dialog says why instead of showing an empty viewer.
    const client = fakeClient({
      getVmScreen: vi.fn(async () => ({
        status: 'ok',
        available: false,
        reason: 'the guest is not drawing to its display yet',
        console: { available: false, reason: 'the guest is not writing to its serial line' },
      })),
    });
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');

    await waitFor(() => expect(document.querySelector('.vm__console-empty')).toBeTruthy());
    expect(document.querySelector('.vm__console-empty').textContent).toContain('not using the display');
    expect(document.querySelector('.vm__console-empty').textContent).toContain(
      'not drawing to a screen and is not writing to its serial console',
    );
    expect(screen.queryByRole('tablist', { name: 'Machine view' })).toBeNull();
    expect(screen.queryByLabelText('Console input')).toBeNull();
  });

  it('tears the screen down when the dialog switches to its create form', async () => {
    // Switching to the create form *unmounts* the Screen pane. A viewer left alive across that switch
    // keeps its canvas attached to a detached element and never paints again — and because none of the
    // effect's other dependencies change, coming back to the machine list would not open a new one
    // either: the reported "the VNC screen goes black when I switch to Create VM, and only closing and
    // re-opening the modal brings it back".
    const client = fakeClient();
    novnc.instances = [];
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');
    await waitFor(() => expect(novnc.instances).toHaveLength(1));
    const first = novnc.instances[0];
    expect(screen.getByLabelText('Machine screen')).toBeTruthy();

    fireEvent.click(screen.getByRole('tab', { name: 'Create a new machine' }));
    await waitFor(() => expect(first.disconnected).toBe(true), 'the pane is gone, so is its viewer');
    expect(client.openVmScreenSocket).toHaveBeenCalledTimes(1);
    expect(screen.queryByLabelText('Machine screen')).toBeNull();

    // Coming back opens a **fresh** viewer, on the element that now exists rather than the dead one.
    fireEvent.click(screen.getByRole('tab', { name: 'Run an existing machine' }));
    await waitFor(() => expect(novnc.instances).toHaveLength(2));
    expect(novnc.instances[1].target).not.toBe(first.target);
    expect(novnc.instances[1].target.className).toBe('vm__screen-surface');
    expect(client.openVmScreenSocket).toHaveBeenCalledTimes(2);
  });

  it('asserts the controls on a fresh screen connection instead of trusting the toggle', async () => {
    // The relay starts **every** websocket view-only (its control watcher is born `false`) and the UI
    // only sent `{"control":true}` when the toggle was flipped — so a pane opened while the controls
    // were *already* on (turning them on from the Console tab, or coming back to the Screen tab after
    // taking control) showed a live screen whose every keystroke and click the relay dropped. Reported
    // as "I enable controls, I cannot type into the VM": this pins the fix.
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');

    // The pane opens on the screen (the machine is `display: vnc`); take control from the console, so
    // the screen that comes back is born with the operator already in charge.
    const before = novnc.instances.length;
    fireEvent.click(screen.getByRole('tab', { name: 'Console' }));
    fireEvent.click(screen.getByRole('button', { name: 'Enable console control' }));
    fireEvent.click(screen.getByRole('tab', { name: 'Screen' }));

    await waitFor(() => expect(novnc.instances.length).toBeGreaterThan(before));
    const viewer = novnc.instances[novnc.instances.length - 1];
    expect(viewer.viewOnly).toBe(false, 'the operator already had control');
    expect(viewer.socket.sent).toEqual([], 'nothing is said before the handshake completes');
    act(() => viewer.fire('connect'));
    expect(viewer.socket.sent).toEqual([JSON.stringify({ control: true })], 'the relay is told on connect');
    expect(document.activeElement).toBe(
      viewer.canvas,
      'and the canvas is handed the keyboard, which noVNC only reads while it has focus',
    );
  });

  it('says why a machine failed, with its own last words', async () => {
    const status = { status: 'ok', workspace: true, available: true, reason: null, vms: [FAILED] };
    const client = fakeClient({
      getVms: () => status,
      loadVms: vi.fn(async () => status),
      openVmSocket: vi.fn(() => {
        throw new Error('no websocket');
      }),
      readVmConsole: vi.fn(async () => ({ status: 'ok', cursor: 0, data: '', truncated: false })),
    });
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    // The name is also the modal's title, so wait for the row itself.
    await waitFor(() => expect(rowFor('ubuntu-24-04-mini')).toBeTruthy());

    // The row carries the reason (not the log), with the whole note as its tooltip…
    const row = rowFor('ubuntu-24-04-mini');
    const inRow = within(row).getByText('the machine exited with exit status: 1');
    expect(inRow.getAttribute('title')).toBe(FAILED_ERROR);
    // …and the pane carries the reason *and* QEMU's own sentence, which is the actionable part.
    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('the machine exited with exit status: 1');
    expect(alert.textContent).toContain("Could not open 'temp/harness-db/vm-images/ubuntu-24-04-mini/media.iso'");
    expect(screen.getByText('the machine failed to start')).toBeTruthy();
    // A machine that died is not a guest that is quiet on its tty: that hint would be a lie.
    expect(screen.queryByText(/not writing to its serial console/)).toBeNull();
  });

  it('starts, stops and resets a machine through the contract', async () => {
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('alpine-virt.iso');

    // alpine is stopped: Start goes through, and the call carries this session and machine.
    fireEvent.click(within(rowFor('alpine')).getByRole('button', { name: 'Start' }));
    await waitFor(() => expect(client.startVm).toHaveBeenCalledWith(SESSION, 'vm-2'));

    // debian runs: Stop. Start is inert for a running machine.
    expect(within(rowFor('debian')).getByRole('button', { name: 'Start' }).disabled).toBe(true);
    fireEvent.click(within(rowFor('debian')).getByRole('button', { name: 'Stop' }));
    await waitFor(() => expect(client.stopVm).toHaveBeenCalledWith(SESSION, 'vm-1'));
  });

  it('asks before resetting, and says the machine only stops and starts again', async () => {
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');

    fireEvent.click(within(rowFor('debian')).getByRole('button', { name: 'Reset' }));
    const dialog = await screen.findByRole('dialog', { name: 'Reset debian?' });
    expect(dialog.textContent).toContain('stops and starts again');
    expect(dialog.textContent).toContain('untouched');
    expect(client.resetVm).not.toHaveBeenCalled();

    fireEvent.click(within(dialog).getByRole('button', { name: 'Reset' }));
    await waitFor(() => expect(client.resetVm).toHaveBeenCalledWith(SESSION, 'vm-1'));
  });

  it('names the target disk in the delete confirmation, and only then deletes', async () => {
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');

    fireEvent.click(within(rowFor('debian')).getByRole('button', { name: 'Delete' }));
    const dialog = await screen.findByRole('dialog', { name: 'Delete debian?' });
    expect(dialog.textContent).toContain('20 GiB');
    expect(client.deleteVm).not.toHaveBeenCalled();

    fireEvent.click(within(dialog).getByRole('button', { name: 'Delete' }));
    await waitFor(() => expect(client.deleteVm).toHaveBeenCalledWith(SESSION, 'vm-1', { deleteDisk: true }));
  });

  it('keeps the console view-only until Controls on, then drives the guest with it', async () => {
    const sockets = [];
    const client = fakeClient({
      openVmSocket: vi.fn(() => {
        const socket = fakeSocket();
        sockets.push(socket);
        return socket;
      }),
    });
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');
    // The relay is the Console pane's: a dialog showing the screen has no console socket open.
    showConsole();
    await waitFor(() => expect(sockets).toHaveLength(1));
    expect(sockets[0]).toBeTruthy();

    // The terminal *is* the console's input: xterm's own surface takes the keyboard, labelled with the
    // pane's word for it.
    const input = await screen.findByLabelText('Console input');
    // The gate is the terminal's own (`disableStdin`), not a sentence beside it: view-only, no key
    // produces data at all.
    fireEvent.keyDown(input, { key: 'l', keyCode: 76 });
    await settle();
    expect(sockets[0].sent).toEqual([]);
    // Where typing stands is in the state strip, because a terminal that answers nothing looks broken.
    expect(screen.getByText(/view only — press “Controls” to type/)).toBeTruthy();
    // What view-only *means* for the guest is the button's tooltip, not a sentence taking the pane's room.
    const off = screen.getByRole('button', { name: 'Enable console control' });
    expect(off.getAttribute('title')).toMatch(/View only/);
    expect(off.getAttribute('title')).toMatch(/do not reach the guest/);
    expect(screen.queryByText(/View only: typing does not reach the guest/)).toBeNull();

    const toggle = screen.getByRole('button', { name: 'Enable console control' });
    expect(toggle.getAttribute('aria-pressed')).toBe('false');
    fireEvent.click(toggle);
    expect(screen.getByRole('button', { name: 'Disable console control' }).textContent).toBe('Controls on');
    expect(screen.getByText(/typing into the guest/)).toBeTruthy();

    // A command typed into the terminal leaves as the guest's own bytes, one keystroke at a time and
    // `Enter` last: the relay writes them to the tty unchanged (`\r`, not a line to be retyped).
    fireEvent.keyDown(input, { key: 'l', keyCode: 76 });
    fireEvent.keyDown(input, { key: 's', keyCode: 83 });
    fireEvent.keyDown(input, { key: 'Enter', keyCode: 13 });
    await waitFor(() => expect(sockets[0].sent).toEqual(['l', 's', '\r']));
    // And the interrupt an operator reaches for first is a byte like any other.
    fireEvent.keyDown(input, { key: 'c', keyCode: 67, ctrlKey: true });
    await waitFor(() => expect(sockets[0].sent).toEqual(['l', 's', '\r', '\u0003']));
  });

  it('shows live websocket text on the terminal', async () => {
    const sockets = [];
    const client = fakeClient({
      openVmSocket: vi.fn(() => {
        const socket = fakeSocket();
        sockets.push(socket);
        return socket;
      }),
    });
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');
    showConsole();
    await waitFor(() => expect(sockets).toHaveLength(1));
    await screen.findByLabelText('Console input');

    await act(async () => {
      sockets[0].onmessage({ data: 'Welcome to Debian\n' });
    });
    await settle();
    expect(drawn()).toContain('Welcome to Debian');
    expect(screen.getByText(/live console/)).toBeTruthy();
  });

  it('falls back to polling the text endpoint when no websocket can be opened', async () => {
    const client = fakeClient({
      openVmSocket: vi.fn(() => {
        throw new Error('no websocket here');
      }),
    });
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    showConsole();
    await screen.findByLabelText('Console input');

    // The pane asks from the **beginning** of the scrollback the harness still holds for the machine
    // (`cursor: 0`): that is what a terminal that opens late — or opens again — is shown.
    await waitFor(() => expect(drawn()).toContain('serial boot'));
    expect(client.readVmConsole).toHaveBeenCalledWith(SESSION, 'vm-1', { maxBytes: 65536, cursor: 0 });
    expect(screen.getByText(/console polling every 1.5 s/)).toBeTruthy();

    // Typing goes through the POST endpoint when there is no relay to write to — verbatim bytes, not a
    // line assembled in the pane.
    fireEvent.click(screen.getByRole('button', { name: 'Enable console control' }));
    const input = screen.getByLabelText('Console input');
    fireEvent.keyDown(input, { key: 'r', keyCode: 82 });
    await settle();
    await waitFor(() => expect(client.writeVmConsole).toHaveBeenCalledWith(SESSION, 'vm-1', 'r', { newline: false }));
  });

  it('says when the guest is not writing to its serial console', async () => {
    const client = fakeClient({
      openVmSocket: vi.fn(() => {
        throw new Error('no websocket');
      }),
      readVmConsole: vi.fn(async () => ({ status: 'ok', cursor: 0, data: '', truncated: false })),
    });
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    showConsole();
    expect(await screen.findByText(/not writing to its serial console/)).toBeTruthy();
    // …and the hint names what the guest's own system has to be told: the harness cannot make a
    // guest write to `ttyS0` it was never pointed at (`§3.6`).
    expect(screen.getByText(/console=tty0 console=ttyS0,115200n8/)).toBeTruthy();
  });

  it('asks at the front whether to run a machine or create one', async () => {
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');

    // The two modes are the dialog's only front door, and "run" is where it starts: the machines
    // and the console are showing, the create form is not.
    const run = screen.getByRole('tab', { name: 'Run an existing machine' });
    const create = screen.getByRole('tab', { name: 'Create a new machine' });
    expect(run.getAttribute('aria-selected')).toBe('true');
    expect(screen.queryByLabelText('Recipe')).toBeNull();

    fireEvent.click(create);
    expect(create.getAttribute('aria-selected')).toBe('true');
    await waitFor(() => expect(client.loadVmRecipes).toHaveBeenCalledWith(SESSION));
    expect(screen.getByLabelText('Machine name')).toBeTruthy();
    expect(screen.queryByText('Machines (2)')).toBeNull();

    // Back to running: the machines are there again, and the form is gone.
    fireEvent.click(run);
    expect(screen.getByText('Machines (2)')).toBeTruthy();
    expect(screen.queryByLabelText('Machine name')).toBeNull();
  });

  it('requires a recipe, and prefills the resources it names', async () => {
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');

    fireEvent.click(screen.getByRole('tab', { name: 'Create a new machine' }));
    await waitFor(() => expect(screen.getByLabelText('Recipe').options.length).toBeGreaterThan(1));

    // Without a recipe there is nothing to create: the backend has no architecture to run.
    fireEvent.change(screen.getByLabelText('Machine name'), { target: { value: 'fresh' } });
    expect(screen.getByRole('button', { name: 'Create machine' }).disabled).toBe(true);
    fireEvent.click(screen.getByRole('button', { name: 'Create machine' }));
    expect(client.createVm).not.toHaveBeenCalled();

    // Choosing one shows what it carries and prefills the numbers, which stay editable.
    fireEvent.change(screen.getByLabelText('Recipe'), { target: { value: 'debian-13-amd64-netinst' } });
    expect(screen.getByText(/x86_64 · q35 · installer: debian-13-amd64-netinst/)).toBeTruthy();
    expect(screen.getByLabelText('Disk size in GB').value).toBe('20');
    expect(screen.getByLabelText('Memory in MB').value).toBe('2048');
    expect(screen.getByLabelText('CPUs').value).toBe('2');
    // There is no screen to choose any more: every machine has a VNC screen (§6.2), and the dialog asks
    // the *guest* whether it is using it.
    fireEvent.change(screen.getByLabelText('Memory in MB'), { target: { value: '3072' } });
    fireEvent.click(screen.getByRole('button', { name: 'Create machine' }));

    await waitFor(() =>
      expect(client.createVm).toHaveBeenCalledWith(SESSION, {
        name: 'fresh',
        recipe: 'debian-13-amd64-netinst',
        disk_gb: 20,
        memory_mb: 3072,
        cpus: 2,
      }),
    );
  });

  it("closes the panel's create form once the machine is made", async () => {
    // The operator's *"the dialog that creates a virtual machine is supposed to close after creating
    // one: currently it is changing internal components instead of closing."* Opened from the panel's
    // machine list, creating is the whole errand — the new machine belongs in the list behind the
    // dialog, which `onChanged` reads again so the row is there at once.
    const client = fakeClient();
    const onClose = vi.fn();
    const onChanged = vi.fn();
    render(
      <VmModal
        client={client}
        sessionId={SESSION}
        onClose={onClose}
        onChanged={onChanged}
        solo
        initialMode="create"
      />,
    );
    await waitFor(() => expect(screen.getByLabelText('Recipe').options.length).toBeGreaterThan(1));
    fireEvent.change(screen.getByLabelText('Machine name'), { target: { value: 'fresh' } });
    fireEvent.change(screen.getByLabelText('Recipe'), { target: { value: 'debian-13-amd64-netinst' } });
    fireEvent.click(screen.getByRole('button', { name: 'Create machine' }));

    await waitFor(() => expect(onClose).toHaveBeenCalled());
    expect(onChanged).toHaveBeenCalled();
    // Nothing was swapped behind the closing dialog: the form is still the form, and the machine view
    // the manager would have shown never appears.
    expect(screen.getByLabelText('Machine name')).toBeTruthy();
    expect(screen.queryByRole('tablist', { name: 'Machine view' })).toBeNull();
  });

  it('shows the machine it just made when the manager has no list behind it', async () => {
    // The manager half *is* the list, so there it stays open and switches to the machine — the
    // behaviour the panel's flow deliberately does not take.
    const client = fakeClient();
    const onClose = vi.fn();
    render(<VmModal client={client} sessionId={SESSION} onClose={onClose} />);
    await screen.findByText('debian-13-base');
    fireEvent.click(screen.getByRole('tab', { name: 'Create a new machine' }));
    await waitFor(() => expect(screen.getByLabelText('Recipe').options.length).toBeGreaterThan(1));
    fireEvent.change(screen.getByLabelText('Machine name'), { target: { value: 'fresh' } });
    fireEvent.change(screen.getByLabelText('Recipe'), { target: { value: 'debian-13-amd64-netinst' } });
    fireEvent.click(screen.getByRole('button', { name: 'Create machine' }));

    await waitFor(() => expect(screen.queryByLabelText('Machine name')).toBeNull());
    expect(onClose).not.toHaveBeenCalled();
  });

  it('says so when there is no recipe yet, and opens the recipe book', async () => {
    const client = fakeClient({ loadVmRecipes: vi.fn(async () => ({ status: 'ok', recipes: [] })) });
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');

    fireEvent.click(screen.getByRole('tab', { name: 'Create a new machine' }));
    await waitFor(() => expect(screen.getByText(/no recipes in this workspace yet/i)).toBeTruthy());
    // A machine cannot be defined without one, and the link says where to write it — what a recipe
    // holds is that button's tooltip, so the line stays a statement of fact instead of a paragraph.
    expect(screen.getByRole('button', { name: 'Create machine' }).disabled).toBe(true);
    const write = screen.getByRole('button', { name: 'Write a recipe' });
    expect(write.getAttribute('title')).toMatch(/architecture this host can run/);

    // The recipe book is its own dialog, and it opens from here (and from the mode bar).
    const loads = client.loadVmRecipes.mock.calls.length;
    fireEvent.click(screen.getByRole('button', { name: 'Write a recipe' }));
    await waitFor(() => expect(screen.getByRole('dialog', { name: 'VM recipes' })).toBeTruthy());
    await waitFor(() => expect(client.loadVmRecipes.mock.calls.length).toBeGreaterThan(loads));
    fireEvent.click(screen.getByRole('button', { name: 'Close VM recipes' }));
    expect(screen.queryByRole('dialog', { name: 'VM recipes' })).toBeNull();

    const again = client.loadVmRecipes.mock.calls.length;
    fireEvent.click(screen.getByRole('button', { name: 'New recipe…' }));
    await waitFor(() => expect(client.loadVmRecipes.mock.calls.length).toBeGreaterThan(again));
    expect(screen.getByRole('dialog', { name: 'VM recipes' })).toBeTruthy();
  });

  it('creates a target disk on a stopped machine only', async () => {
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('alpine-virt.iso');

    // The running machine's disks are read-only: stop it first.
    fireEvent.click(screen.getByRole('button', { name: 'Disks' }));
    expect(screen.getByText(/Stop the machine before creating/)).toBeTruthy();

    fireEvent.click(screen.getByText('alpine'));
    fireEvent.change(screen.getByLabelText('Target disk size in GB'), { target: { value: '40' } });
    fireEvent.click(screen.getByRole('button', { name: 'Create disk' }));
    await waitFor(() => expect(client.createVmDisk).toHaveBeenCalledWith(SESSION, 'vm-2', { sizeGb: 40 }));
  });

  it('polls the machine list while it is open, and stops on unmount', async () => {
    vi.useFakeTimers();
    try {
      const client = fakeClient();
      const { unmount } = render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
      await act(async () => {
        await Promise.resolve();
      });
      expect(client.loadVms).toHaveBeenCalledTimes(1);

      await act(async () => {
        vi.advanceTimersByTime(2000);
        await Promise.resolve();
      });
      expect(client.loadVms.mock.calls.length).toBeGreaterThanOrEqual(2);

      unmount();
      const after = client.loadVms.mock.calls.length;
      await act(async () => {
        vi.advanceTimersByTime(4000);
        await Promise.resolve();
      });
      expect(client.loadVms.mock.calls.length).toBe(after);
    } finally {
      vi.useRealTimers();
    }
  });

  it('maximizes to fill the browser region, and Escape restores instead of closing', async () => {
    const onClose = vi.fn();
    render(<VmModal client={fakeClient()} sessionId={SESSION} onClose={onClose} />);
    await screen.findByText('debian-13-base');

    expect(document.querySelector('.modal--vm').className).not.toContain('modal--vm--maximized');
    fireEvent.click(screen.getByRole('button', { name: 'Maximize the VM view' }));
    expect(document.querySelector('.modal--vm').className).toContain('modal--vm--maximized');
    // The footer steps aside so only the top bar is left.
    expect(document.querySelector('.modal__footer')).toBeNull();

    fireEvent.keyDown(window, { key: 'Escape' });
    expect(onClose).not.toHaveBeenCalled();
    expect(document.querySelector('.modal--vm').className).not.toContain('modal--vm--maximized');

    // …and once windowed again, Escape closes as it always did.
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('acts on the selected machine from the footer', async () => {
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('debian-13-base');

    // The first row is selected: the footer stops it.
    fireEvent.click(screen.getByRole('button', { name: 'Stop the selected machine' }));
    await waitFor(() => expect(client.stopVm).toHaveBeenCalledWith(SESSION, 'vm-1'));

    // Selecting the stopped machine turns the same control into Start.
    fireEvent.click(screen.getByText('alpine'));
    fireEvent.click(screen.getByRole('button', { name: 'Start the selected machine' }));
    await waitFor(() => expect(client.startVm).toHaveBeenCalledWith(SESSION, 'vm-2'));

    // The footer's delete is the same confirmed action as the row's.
    fireEvent.click(screen.getByRole('button', { name: 'Delete the selected machine' }));
    const dialog = await screen.findByRole('dialog', { name: 'Delete alpine?' });
    fireEvent.click(within(dialog).getByRole('button', { name: 'Delete' }));
    await waitFor(() => expect(client.deleteVm).toHaveBeenCalledWith(SESSION, 'vm-2', { deleteDisk: true }));
  });

  it('closes on Escape', async () => {
    const onClose = vi.fn();
    render(<VmModal client={fakeClient()} sessionId={SESSION} onClose={onClose} />);
    await screen.findByText('debian-13-base');
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(onClose).toHaveBeenCalled();
  });

  it('shows the backend sentence when an action is refused', async () => {
    const client = fakeClient({ startVm: vi.fn(async () => ({ status: 'error', error: 'the host has no KVM' })) });
    render(<VmModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await screen.findByText('alpine-virt.iso');

    fireEvent.click(within(rowFor('alpine')).getByRole('button', { name: 'Start' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('the host has no KVM');
  });
});

// --- the Tool box buttons ---------------------------------------------------

const VM_DISABLED = "the VM feature is disabled for workspace 'plain'; enable it in the workspace's settings";

function notebookClient(overrides = {}) {
  return {
    subscribe: () => () => {},
    getVms: () => ({ status: 'ok', workspace: true, available: true, reason: null, vms: [DEBIAN, ALPINE] }),
    loadVms: vi.fn(async () => ({})),
    getVmImages: () => IMAGES,
    loadVmImages: vi.fn(async () => IMAGES),
    loadVmRecipes: vi.fn(async () => RECIPES),
    loadVmArchitectures: vi.fn(async () => ({ status: 'ok', architectures: [] })),
    getDesktop: () => ({ available: true, running: true, display: ':0', geometry: '1280x800', reason: null }),
    loadDesktop: async () => ({}),
    startDesktop: async () => ({ running: true }),
    getProviders: () => [],
    loadProviders: async () => [],
    listProject: async (sessionId, path) => ({ path, entries: [] }),
    readProjectFile: async (sessionId, path) => ({ kind: 'text', path, text: '' }),
    getSkills: () => ({ skills: [], pending: [], enabled: 0 }),
    loadSkills: async () => ({}),
    saveSkill: async () => ({}),
    deleteSkill: async () => ({}),
    setSkillEnabled: async () => ({}),
    approveSkill: async () => ({}),
    rejectSkill: async () => ({}),
    ...overrides,
  };
}

describe('VmModal — the display dialog', () => {
  // `specs/virtual-machine-front-end.md` → *The dialog that runs the VM*: it is the display and the
  // thin bar over it. The list, the create form and the actions live in the panel (`VmPanel.jsx`).

  it('is only the display: no machine list, no create form, no manager footer', async () => {
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} focusVm="vm-2" solo onClose={vi.fn()} />);
    expect(await screen.findByRole('heading', { name: 'alpine' })).toBeTruthy();
    expect(screen.queryByRole('region', { name: 'Machines' })).toBeNull();
    expect(screen.queryByRole('tab', { name: 'Create a new machine' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Delete the selected machine' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Disks' })).toBeNull();
  });

  it("is as wide as the guest's screen, with a square floor", async () => {
    // The operator's *"when we are running a VM keep the height having 80% while width to be automatic,
    // with a minimal size equals the height"*. The React half is this: the dialog carries the run class
    // and the guest's own shape, read off the canvas noVNC paints into; the stylesheet turns that into
    // `width: min(80vh × ratio, 96vw)` with `min-width: 80vh`, so a ratio of 1 — before a framebuffer
    // has arrived, and for a guest taller than it is wide — is the square floor.
    const observers = [];
    class FakeResizeObserver {
      constructor(callback) {
        this.callback = callback;
        observers.push(this);
      }
      observe(target) {
        this.target = target;
      }
      disconnect() {
        this.disconnected = true;
      }
    }
    const previous = globalThis.ResizeObserver;
    globalThis.ResizeObserver = FakeResizeObserver;
    try {
      const client = fakeClient();
      render(<VmModal client={client} sessionId={SESSION} focusVm="vm-1" solo onClose={vi.fn()} />);
      await screen.findByLabelText('Machine screen');

      const dialog = document.querySelector('.modal--vm');
      expect(dialog.className).toContain('modal--vm--run');
      expect(dialog.style.getPropertyValue('--vm-screen-ratio')).toBe('1', 'square until the guest says otherwise');

      // The viewer watches the framebuffer's own canvas, and the guest's mode arrives as its dimensions.
      expect(observers).toHaveLength(1);
      const canvas = observers[0].target;
      expect(canvas.tagName).toBe('CANVAS');
      canvas.width = 1280;
      canvas.height = 800;
      act(() => observers[0].callback([]));
      expect(dialog.style.getPropertyValue('--vm-screen-ratio')).toBe('1.6', '1280×800 is 1.6');

      // A guest that changes its mode changes the dialog with it…
      canvas.width = 1024;
      canvas.height = 768;
      act(() => observers[0].callback([]));
      expect(dialog.style.getPropertyValue('--vm-screen-ratio')).toBe(String(1024 / 768));

      // …and closing the pane stops the watching.
      cleanup();
      expect(observers[0].disconnected).toBe(true);
    } finally {
      globalThis.ResizeObserver = previous;
    }
  });

  it('maximizes to a single thin bar: the control gate and the way back', async () => {
    // The operator's report: *"When we maximize it is supposed to have a single thin bar on the top,
    // currently we have two horizontal spaces, one showing the restore button and the other showing
    // live screen and machine information"*. Maximized, the bar is the gate and Restore, and the state
    // row (the screen's condition and the machine's addresses) is not drawn at all: the guest's screen
    // gets every other pixel.
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} focusVm="vm-1" solo onClose={vi.fn()} />);
    // Not maximized, the row is there — it is the bar's second line, and it is what says the screen is
    // live and where the machine can be reached.
    await screen.findByLabelText('Machine screen');
    expect(document.querySelector('.vm__console-head')).toBeTruthy();
    expect(document.querySelector('.vm__network')).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'Maximize the VM view' }));
    expect(document.querySelector('.modal--vm').className).toContain('modal--vm--maximized');

    // One bar: the gate, the way back — and nothing else.
    expect(screen.getByRole('button', { name: 'Enable console control' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Restore the VM view' })).toBeTruthy();
    expect(screen.queryByRole('heading', { name: 'debian' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Close virtual machines' })).toBeNull();
    expect(document.querySelector('.vm__console-head')).toBeNull();
    expect(document.querySelector('.vm__network')).toBeNull();
    // The screen is still there — that is what the free space is for.
    expect(screen.getByLabelText('Machine screen')).toBeTruthy();

    // The gate works from up there too, which is the point of keeping it in the bar.
    fireEvent.click(screen.getByRole('button', { name: 'Enable console control' }));
    expect(screen.getByRole('button', { name: 'Disable console control' }).textContent).toBe('Controls on');

    fireEvent.click(screen.getByRole('button', { name: 'Restore the VM view' }));
    expect(await screen.findByRole('heading', { name: 'debian' })).toBeTruthy();
    expect(document.querySelector('.vm__console-head')).toBeTruthy();
  });

  it('does not tell the operator a running machine is running', async () => {
    // *"The running machine modal dialog is not supposed to show a label 'running', we know it is
    // running already."* This dialog is the running machine's own view, so the chip is left for the
    // news: a machine that stopped, failed or is still starting under the operator.
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} focusVm="vm-1" solo onClose={vi.fn()} />);
    await screen.findByLabelText('Machine screen');
    expect(document.querySelector('.vm__state')).toBeNull();
    cleanup();

    // The stopped machine does say so — that is what the chip is for.
    render(<VmModal client={client} sessionId={SESSION} focusVm="vm-2" solo onClose={vi.fn()} />);
    await waitFor(() => expect(document.querySelector('.vm__state')?.textContent).toBe('stopped'));
  });

  it('is a form, not a screen: the create dialog\'s bar carries none of the display controls', async () => {
    // The operator's report: *"Screen, Console, Screenshot and View Only — we do not care about them
    // when creating a VM"*. They leaked into the create form because the pane availability defaults to
    // *available* until something has been probed, so the display's strip rendered with no machine at
    // all. A form is not a screen: only the title and the way out belong in that bar.
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} initialMode="create" solo onClose={vi.fn()} />);
    expect(await screen.findByRole('heading', { name: 'New machine' })).toBeTruthy();
    expect(screen.getByLabelText('Machine name')).toBeTruthy();

    expect(screen.queryByRole('tab', { name: 'Screen' })).toBeNull();
    expect(screen.queryByRole('tab', { name: 'Console' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Screenshot' })).toBeNull();
    expect(screen.queryByRole('button', { name: /console control/ })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Maximize the VM view' })).toBeNull();
    expect(screen.getByRole('button', { name: 'Close virtual machines' })).toBeTruthy();
  });

  it('opens straight on the create form when the panel asked for one', async () => {
    const client = fakeClient();
    render(<VmModal client={client} sessionId={SESSION} initialMode="create" onClose={vi.fn()} />);
    expect(await screen.findByRole('tab', { name: 'Create a new machine' })).toBeTruthy();
    expect(screen.getByLabelText('Machine name')).toBeTruthy();
  });
});

describe('Notebook — the Virtual machines tab', () => {
  function renderVmTab(client) {
    render(<Notebook client={client} sessionId={SESSION} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Virtual machines' }));
  }

  it('is one tab holding three lists, and the machines are under the first', async () => {
    // `specs/virtual-machine-front-end.md` → *Notebook at the right*: a tab for the VM surfaces, with
    // its own notebook inside (VM list / Recipe list / Image list).
    renderVmTab(notebookClient());
    expect(screen.getByRole('tab', { name: 'VM list' }).getAttribute('aria-selected')).toBe('true');
    expect(screen.getByRole('tab', { name: 'Recipe list' })).toBeTruthy();
    expect(screen.getByRole('tab', { name: 'Image list' })).toBeTruthy();
    // A row is the machine's name, and nothing else is in it.
    const rows = await screen.findAllByRole('button', { name: /^(debian|alpine)/ });
    expect(rows.length).toBe(2);
    expect(rows[0].textContent).toMatch(/debian|alpine/);
  });

  it('reads the workspace\'s machines when it is opened', () => {
    const client = notebookClient();
    renderVmTab(client);
    expect(client.loadVms).toHaveBeenCalledWith(SESSION);
  });

  it('says why, and disables everything, when the workspace cannot run machines', () => {
    const client = notebookClient({
      getVms: () => ({ status: 'ok', workspace: false, available: false, reason: VM_DISABLED, vms: [] }),
    });
    renderVmTab(client);
    expect(screen.getAllByText(VM_DISABLED).length).toBeGreaterThanOrEqual(1);
    expect(screen.getByRole('button', { name: 'Create a machine' }).disabled).toBe(true);
    expect(screen.getByRole('button', { name: 'Start the selected machine' }).disabled).toBe(true);
    expect(screen.getByRole('button', { name: 'Delete the selected machine' }).disabled).toBe(true);
  });
});

// --- the client half --------------------------------------------------------

describe('HarnessClient — the VM surface', () => {
  it('sends the VM switch only when it changed, and adopts it from the reply', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return {
          ok: true,
          json: async () => ({ status: 'ok', workspace_id: 'ws-1', name: 'plain', desktop: false, desktop_geometry: '1280x800', gpu: false, vm: true }),
        };
      },
      WebSocketImpl: () => ({ close() {}, send() {} }),
    });
    client._workspaces = [{ id: 'ws-1', name: 'plain', vm: false }];

    await client.configureWorkspace('ws-1', { name: 'plain' });
    expect(JSON.parse(calls[0].opts.body)).toEqual({ name: 'plain' });

    await client.configureWorkspace('ws-1', { vm: true });
    expect(JSON.parse(calls[1].opts.body)).toEqual({ vm: true });
    // The dialog that reopens reads this list, so the reply's switch is the one stored.
    expect(client.getWorkspaces()[0].vm).toBe(true);
  });

  it('corrects an image\'s metadata without sending the file or the kind', async () => {
    // `PATCH /api/vm-images/{id}` takes the fields the backend validates by kind — never `kind`
    // itself and never bytes (`MediaChanges` has neither): an edit is what an item is *called*.
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts, body: opts?.body ? JSON.parse(opts.body) : null });
        return { ok: true, json: async () => ({ status: 'ok', image: { id: 'iso-1', name: 'renamed.iso' } }) };
      },
      WebSocketImpl: () => ({ close() {}, send() {} }),
    });
    await client.updateVmImage('sess-1', 'iso-1', { name: 'renamed.iso', notes: 'by hand' });

    const patch = calls.find((call) => call.opts?.method === 'PATCH');
    expect(patch.url).toContain('/api/vm-images/iso-1');
    expect(patch.body).toEqual({ session_id: 'sess-1', name: 'renamed.iso', notes: 'by hand' });
    expect(patch.body).not.toHaveProperty('kind');
    expect(patch.body).not.toHaveProperty('file');
  });

  it('loads the VM status and points the console socket at the relay', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url) => {
        calls.push(url);
        return { ok: true, json: async () => ({ status: 'ok', workspace: true, available: true, reason: null, vms: [DEBIAN] }) };
      },
      WebSocketImpl: () => ({ close() {}, send() {} }),
    });

    const status = await client.loadVms(SESSION);
    expect(calls[0]).toContain(`/api/vms?session_id=${SESSION}`);
    expect(status.vms).toHaveLength(1);
    expect(client.getVms(SESSION).available).toBe(true);
    expect(client.getVms('other')).toBeNull();
    expect(client.vmSocketUrl(SESSION, 'vm-1')).toMatch(
      /^ws:\/\/[^/]+\/ws\/vm\?session_id=sess-1&vm=vm-1$/,
    );
  });

  it('reports a refused mutation with the backend sentence', async () => {
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: false, status: 409, json: async () => ({ status: 'error', error: 'the machine is running' }) }),
      WebSocketImpl: () => ({ close() {}, send() {} }),
    });
    const result = await client.deleteVm(SESSION, 'vm-1', { deleteDisk: true });
    expect(result).toEqual({ status: 'error', error: 'the machine is running' });
  });

  it('changes a stopped machine’s own fields over PATCH, and re-reads the list', async () => {
    const requests = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts = {}) => {
        requests.push({ url, method: opts.method, body: opts.body });
        return { ok: true, json: async () => ({ status: 'ok', workspace: true, available: true, reason: null, vms: [] }) };
      },
      WebSocketImpl: () => ({ close() {}, send() {} }),
    });

    await client.updateVm(SESSION, 'vm-2', { display: 'vnc' });
    expect(requests[0].method).toBe('PATCH');
    expect(requests[0].url).toContain('/api/vms/vm-2');
    expect(JSON.parse(requests[0].body)).toEqual({ session_id: SESSION, display: 'vnc' });
    // The reply is the fresh status, so the store the modal reads is re-seeded.
    expect(requests[1].url).toContain(`/api/vms?session_id=${SESSION}`);
  });

  it('writes, edits and removes a recipe over the contract’s own verbs', async () => {
    const requests = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts = {}) => {
        requests.push({ url, method: opts.method, body: opts.body });
        return { ok: true, json: async () => ({ status: 'ok' }) };
      },
      WebSocketImpl: () => ({ close() {}, send() {} }),
    });

    await client.createVmRecipe(SESSION, { name: 'My Alpine', arch: 'x86_64' });
    expect(requests[0].method).toBe('POST');
    expect(requests[0].url).toContain('/api/vm-recipes');
    expect(JSON.parse(requests[0].body)).toEqual({
      session_id: SESSION,
      recipe: { name: 'My Alpine', arch: 'x86_64' },
    });

    // An edit replaces the recipe in place: the id is the path, never the body.
    await client.updateVmRecipe(SESSION, 'my-alpine', { name: 'My Alpine', arch: 'x86_64' });
    expect(requests[1].method).toBe('PATCH');
    expect(requests[1].url).toContain('/api/vm-recipes/my-alpine');
    expect(JSON.parse(requests[1].body).session_id).toBe(SESSION);

    await client.deleteVmRecipe(SESSION, 'my-alpine');
    expect(requests[2].method).toBe('DELETE');
    expect(requests[2].url).toContain(`/api/vm-recipes/my-alpine?session_id=${SESSION}`);

    await client.loadVmArchitectures(SESSION);
    expect(requests[3].url).toContain(`/api/vm-architectures?session_id=${SESSION}`);
  });

  it('uploads an image as a raw body with progress and the query descriptors', async () => {
    const requests = [];
    class FakeXHR {
      constructor() {
        requests.push(this);
        this.upload = {};
        this.status = 201;
        this.responseText = JSON.stringify({ status: 'ok', image: { id: 'img-1' } });
      }
      open(method, url) {
        this.method = method;
        this.url = url;
      }
      setRequestHeader(name, value) {
        this.headers = { ...(this.headers ?? {}), [name]: value };
      }
      send(body) {
        this.body = body;
        // A completed request: the client's `onload` is what resolves the upload.
        this.onload?.();
      }
    }
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => ({}) }),
      WebSocketImpl: () => ({ close() {}, send() {} }),
      XMLHttpRequestImpl: FakeXHR,
    });

    const progress = [];
    const file = new File(['bytes'], 'debian.iso');
    const result = await client.uploadVmImage({
      sessionId: SESSION,
      file,
      kind: 'installer',
      name: 'debian-13-netinst',
      arch: 'x86_64',
      virtualSize: '400M',
      onProgress: (value) => progress.push(value),
    });

    const request = requests[0];
    expect(request.method).toBe('POST');
    expect(request.url).toContain('/api/vm-images/upload?');
    expect(request.url).toContain(`session_id=${SESSION}`);
    expect(request.url).toContain('kind=installer');
    expect(request.url).toContain('name=debian-13-netinst');
    expect(request.url).toContain('arch=x86_64');
    expect(request.url).toContain('virtual_size=400M');
    expect(request.headers['Content-Type']).toBe('application/octet-stream');
    expect(request.body).toBe(file);
    expect(result.status).toBe('ok');

    // The bar is driven by the XHR's own upload progress.
    request.upload.onprogress({ lengthComputable: true, loaded: 5, total: 10 });
    expect(progress).toEqual([0.5]);
  });

  it('shows the server sentence when an upload fails', async () => {
    class FailingXHR {
      constructor() {
        this.upload = {};
        this.status = 413;
        this.responseText = JSON.stringify({ status: 'error', error: 'the image is larger than the free space' });
      }
      open() {}
      setRequestHeader() {}
      send() {
        this.onload();
      }
    }
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => ({}) }),
      WebSocketImpl: () => ({ close() {}, send() {} }),
      XMLHttpRequestImpl: FailingXHR,
    });
    const result = await client.uploadVmImage({ sessionId: SESSION, file: new File(['x'], 'x.iso'), kind: 'base', name: 'x' });
    expect(result).toEqual({ status: 'error', error: 'the image is larger than the free space' });
  });
});
