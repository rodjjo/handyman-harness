import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/react';
import VmPanel from '../src/VmPanel.jsx';

/**
 * The **Virtual machines** tab (`specs/virtual-machine-front-end.md` → *Notebook at the right*).
 *
 * One tab, three lists, and the actions that belong to whatever is selected: **icon buttons with
 * hints**, no captions. These tests are about the panel's own behaviour — which list is showing, what
 * the toolbar does to the selection, and the three confirmations the spec asks for (delete a machine,
 * stop it, restart it). The dialogs the buttons open have their own suites.
 */

const SESSION = 'sess-1';

const RUNNING = {
  id: 'vm-1',
  name: 'debian',
  state: 'running',
  arch: 'x86_64',
  memory_mb: 2048,
  cpus: 2,
  disk_gb: 20,
  tpm: false,
  share: null,
  keyboard: 'en-us',
  ip: '10.177.0.2',
  ip6: 'fe80::1',
  accel: 'kvm',
  network: 'socket',
  display: 'vnc',
  ports: [],
  disk_bytes: 1024,
  error: null,
  network_detail: null,
};

const STOPPED = { ...RUNNING, id: 'vm-2', name: 'alpine', state: 'stopped' };
const RECIPES = { status: 'ok', recipes: [{ id: 'r1', name: 'Alpine mini' }, { id: 'r2', name: 'Debian netinst' }] };
const IMAGES = {
  status: 'ok',
  workspace: true,
  available: true,
  images: [
    { id: 'i1', name: 'alpine-virt.iso', kind: 'installer', arch: 'x86_64', in_use_by: [] },
    { id: 'i2', name: 'debian-base.qcow2', kind: 'base', arch: 'x86_64', in_use_by: ['debian'] },
  ],
};

afterEach(cleanup);

/// The host half of the status (`specs/qemu-vms-specs.md` §0.2): this host's KVM, nested
/// virtualization, and the sentence a machine of the host's own architecture gets without it.
const STATUS = {
  status: 'ok',
  workspace: true,
  available: true,
  reason: null,
  kvm: true,
  kvm_reason: '',
  nested: true,
  nested_reason: '',
  native_needs_kvm: '',
  vms: [RUNNING, STOPPED],
};

function fakeClient(overrides = {}) {
  return {
    subscribe: () => () => {},
    getVms: () => ({ ...STATUS }),
    loadVms: vi.fn(async () => ({ ...STATUS })),
    getVmImages: () => IMAGES,
    loadVmImages: vi.fn(async () => IMAGES),
    loadVmRecipes: vi.fn(async () => RECIPES),
    loadVmArchitectures: vi.fn(async () => ({ status: 'ok', architectures: [] })),
    startVm: vi.fn(async () => ({ status: 'ok', vm: { ...STOPPED, state: 'running' } })),
    stopVm: vi.fn(async () => ({ status: 'ok', vm: { ...RUNNING, state: 'stopped' } })),
    resetVm: vi.fn(async () => ({ status: 'ok', vm: RUNNING })),
    deleteVm: vi.fn(async () => ({ status: 'ok', vm: 'vm-1' })),
    deleteVmRecipe: vi.fn(async () => ({ status: 'ok' })),
    deleteVmImage: vi.fn(async () => ({ status: 'ok' })),
    ...overrides,
  };
}

function renderPanel(client) {
  return render(<VmPanel client={client} sessionId={SESSION} />);
}

describe('VmPanel — the lists', () => {
  it('shows the workspace machines by name, and only the name', async () => {
    const client = fakeClient();
    renderPanel(client);
    expect(client.loadVms).toHaveBeenCalledWith(SESSION);

    const debian = await screen.findByRole('button', { name: /^debian/ });
    expect(debian.textContent).toBe('debian');
    // The state is a chip whose accessible name says it, not text in the row.
    expect(screen.getByLabelText('state: running')).toBeTruthy();
    expect(screen.getByLabelText('state: stopped')).toBeTruthy();
    expect(screen.getByText('1 of 2 machines are up')).toBeTruthy();
  });

  it('has the three lists the spec asks for, and switches between them', async () => {
    const client = fakeClient();
    renderPanel(client);
    expect(screen.getByRole('tab', { name: 'VM list' }).getAttribute('aria-selected')).toBe('true');

    fireEvent.click(screen.getByRole('tab', { name: 'Recipe list' }));
    expect(await screen.findByRole('button', { name: 'Alpine mini' })).toBeTruthy();
    expect(screen.getByText('2 recipes')).toBeTruthy();

    fireEvent.click(screen.getByRole('tab', { name: 'Image list' }));
    expect(await screen.findByRole('button', { name: 'alpine-virt.iso' })).toBeTruthy();
    expect(screen.getByText('2 images')).toBeTruthy();
  });

  it('keeps the actions of a list out of its scrolling body', async () => {
    // *"buttons at the top"*: they have to stay reachable however long the list is, so they are not
    // inside the element that scrolls.
    const client = fakeClient();
    renderPanel(client);
    await screen.findByRole('button', { name: /^debian/ });
    const toolbar = screen.getByRole('toolbar', { name: 'VM list actions' });
    const list = screen.getByRole('list', { name: 'Machines' });
    expect(toolbar.contains(list)).toBe(false);
    expect(list.contains(toolbar)).toBe(false);
  });
});

describe('VmPanel — the machine actions', () => {
  it('disables them until a machine is selected, and enables the ones its state allows', async () => {
    const client = fakeClient();
    renderPanel(client);
    await screen.findByRole('button', { name: /^debian/ });

    expect(screen.getByRole('button', { name: 'Start the selected machine' }).disabled).toBe(true);
    expect(screen.getByRole('button', { name: 'Show the running machine' }).disabled).toBe(true);

    // A stopped machine may be started, and not stopped; a running one the other way round.
    fireEvent.click(screen.getByRole('button', { name: /^alpine/ }));
    expect(screen.getByRole('button', { name: 'Start the selected machine' }).disabled).toBe(false);
    expect(screen.getByRole('button', { name: 'Stop the selected machine' }).disabled).toBe(true);
    expect(screen.getByRole('button', { name: 'Show the running machine' }).disabled).toBe(true);

    fireEvent.click(screen.getByRole('button', { name: /^debian/ }));
    expect(screen.getByRole('button', { name: 'Stop the selected machine' }).disabled).toBe(false);
    expect(screen.getByRole('button', { name: 'Show the running machine' }).disabled).toBe(false);
  });

  it('starts the selected machine and shows it running', async () => {
    // The operator's *"When we start a virtual machine it is supposed to open the running machine modal
    // dialog."* Starting is watching it come up, and the display dialog is where that happens — so the
    // start opens it, on the machine the backend just reported (not on the row's stale copy).
    const client = fakeClient();
    renderPanel(client);
    fireEvent.click(await screen.findByRole('button', { name: /^alpine/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Start the selected machine' }));
    await waitFor(() => expect(client.startVm).toHaveBeenCalledWith(SESSION, 'vm-2'));

    expect(await screen.findByRole('dialog', { name: 'Virtual machines' })).toBeTruthy();
    expect(await screen.findByRole('heading', { name: 'alpine' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Maximize the VM view' })).toBeTruthy();
    // The list behind it is not what is on screen any more: the display is.
    expect(screen.queryByRole('region', { name: 'Machines' })).toBeNull();
  });

  it("opens nothing when the start is refused, and shows the backend's sentence", async () => {
    const client = fakeClient({
      startVm: vi.fn(async () => ({ status: 'error', error: 'the machine has no disk yet' })),
    });
    renderPanel(client);
    fireEvent.click(await screen.findByRole('button', { name: /^alpine/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Start the selected machine' }));

    expect(await screen.findByText('the machine has no disk yet')).toBeTruthy();
    expect(screen.queryByRole('dialog', { name: 'Virtual machines' })).toBeNull();
  });

  it('asks before stopping, and stops when the operator says yes', async () => {
    const client = fakeClient();
    renderPanel(client);
    fireEvent.click(await screen.findByRole('button', { name: /^debian/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Stop the selected machine' }));

    expect(await screen.findByText('Stop debian?')).toBeTruthy();
    expect(client.stopVm).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Stop' }));
    await waitFor(() => expect(client.stopVm).toHaveBeenCalledWith(SESSION, 'vm-1'));
  });

  it('asks before restarting', async () => {
    const client = fakeClient();
    renderPanel(client);
    fireEvent.click(await screen.findByRole('button', { name: /^alpine/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Restart the selected machine' }));
    expect(await screen.findByText('Restart alpine?')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Restart' }));
    await waitFor(() => expect(client.resetVm).toHaveBeenCalledWith(SESSION, 'vm-2'));
  });

  it('asks before deleting, and names the disk that goes with it', async () => {
    const client = fakeClient();
    renderPanel(client);
    fireEvent.click(await screen.findByRole('button', { name: /^debian/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Delete the selected machine' }));

    expect(await screen.findByText('Delete debian?')).toBeTruthy();
    expect(screen.getByText(/target disk \(1\.0 KiB\)/)).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    await waitFor(() => expect(client.deleteVm).toHaveBeenCalledWith(SESSION, 'vm-1', { deleteDisk: true }));
  });

  it('opens the display for the running machine, without the manager\'s list', async () => {
    // The spec's display dialog is *only* the display: the panel is the list, so the dialog that opens
    // from here must not carry a second one.
    const client = fakeClient();
    renderPanel(client);
    fireEvent.click(await screen.findByRole('button', { name: /^debian/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Show the running machine' }));

    expect(await screen.findByRole('dialog', { name: 'Virtual machines' })).toBeTruthy();
    expect(screen.queryByRole('region', { name: 'Machines' })).toBeNull();
  });

  it('opens the create form from its own button', async () => {
    const client = fakeClient();
    renderPanel(client);
    await screen.findByRole('button', { name: /^debian/ });
    fireEvent.click(screen.getByRole('button', { name: 'Create a machine' }));
    // The create **form** alone: a machine is defined from a recipe, and the list it would have shown
    // is the one behind this dialog (no mode switch, no machine list inside it).
    expect(await screen.findByLabelText('Machine name')).toBeTruthy();
    expect(screen.getByLabelText('Recipe')).toBeTruthy();
    expect(screen.queryByRole('region', { name: 'Machines' })).toBeNull();
    expect(screen.queryByRole('tab', { name: 'Run an existing machine' })).toBeNull();
  });

  it('closes the create form when the machine is made, and re-reads the list behind it', async () => {
    // The operator's *"the dialog that creates a virtual machine is supposed to close after creating
    // one"*: the panel's list is what is behind the form, so a created machine ends the dialog and the
    // list is read again — the new row is there at once instead of on the next two-second tick.
    const fresh = { ...STOPPED, id: 'vm-9', name: 'fresh' };
    let created = false;
    const client = fakeClient({
      createVm: vi.fn(async () => {
        created = true;
        return { status: 'ok', vm: fresh };
      }),
      loadVms: vi.fn(async () => ({
        status: 'ok',
        workspace: true,
        available: true,
        reason: null,
        vms: created ? [RUNNING, STOPPED, fresh] : [RUNNING, STOPPED],
      })),
    });
    renderPanel(client);
    await screen.findByRole('button', { name: /^debian/ });
    fireEvent.click(screen.getByRole('button', { name: 'Create a machine' }));
    await screen.findByLabelText('Machine name');
    fireEvent.change(screen.getByLabelText('Machine name'), { target: { value: 'fresh' } });
    fireEvent.change(screen.getByLabelText('Recipe'), { target: { value: 'r1' } });
    const reads = client.loadVms.mock.calls.length;
    fireEvent.click(screen.getByRole('button', { name: 'Create machine' }));

    await waitFor(() => expect(screen.queryByLabelText('Machine name')).toBeNull());
    await waitFor(() => expect(client.loadVms.mock.calls.length).toBeGreaterThan(reads));
    // …and the machine it made is in the list, not just in the backend's answer.
    expect(await screen.findByRole('button', { name: /^fresh/ })).toBeTruthy();
  });

  it('asks for a *blank* form when creating, even with a row selected', async () => {
    // The action carries which item it is about: a Create that reused the selection would open the
    // editor of the thing already highlighted (`editId` is only set by Edit).
    const client = fakeClient();
    renderPanel(client);
    fireEvent.click(screen.getByRole('tab', { name: 'Image list' }));
    fireEvent.click(await screen.findByRole('button', { name: 'alpine-virt.iso' }));
    fireEvent.click(screen.getByRole('button', { name: 'Add an image' }));
    const dialog = await screen.findByRole('dialog', { name: 'VM images' });
    expect(dialog).toBeTruthy();
    // The upload form's file picker is there; the selected item's name is not prefilled in an editor.
    expect(screen.queryByLabelText('Image name')).toBeNull();
  });

  it('opens the settings dialog on the selected machine', async () => {
    // The edit dialog is where memory, the shared folder, the installation image and the **ports
    // table** live (`VmEditModal.jsx`); the panel only decides which machine it is about.
    const client = fakeClient();
    renderPanel(client);
    fireEvent.click(await screen.findByRole('button', { name: /^alpine/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Configure the selected machine' }));
    const dialog = await screen.findByRole('dialog', { name: 'Machine settings' });
    expect(dialog).toBeTruthy();
    expect(client.loadVmImages).toBeDefined();
  });

  it('opens the machine information dialog', async () => {
    const client = fakeClient();
    renderPanel(client);
    fireEvent.click(await screen.findByRole('button', { name: /^debian/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Machine information' }));
    expect(await screen.findByRole('dialog', { name: 'Machine information' })).toBeTruthy();
  });

  it('shows the backend\'s sentence when an action is refused', async () => {
    const client = fakeClient({ startVm: vi.fn(async () => ({ status: 'error', error: 'the machine is already running' })) });
    renderPanel(client);
    fireEvent.click(await screen.findByRole('button', { name: /^alpine/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Start the selected machine' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('the machine is already running');
  });
});

describe('VmPanel — recipes and images', () => {
  it('offers the recipe actions on the selection, and confirms a delete', async () => {
    const client = fakeClient();
    renderPanel(client);
    fireEvent.click(screen.getByRole('tab', { name: 'Recipe list' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Alpine mini' }));

    fireEvent.click(screen.getByRole('button', { name: 'Delete the selected recipe' }));
    expect(await screen.findByText('Delete the recipe Alpine mini?')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    await waitFor(() => expect(client.deleteVmRecipe).toHaveBeenCalledWith(SESSION, 'r1'));
  });

  it('refuses to remove an image that a machine is using, with a sentence', async () => {
    const client = fakeClient();
    renderPanel(client);
    fireEvent.click(screen.getByRole('tab', { name: 'Image list' }));
    fireEvent.click(await screen.findByRole('button', { name: 'debian-base.qcow2' }));
    fireEvent.click(screen.getByRole('button', { name: 'Remove the selected image' }));

    expect(await screen.findByRole('alert')).toHaveTextContent('debian-base.qcow2 is in use by debian');
    expect(client.deleteVmImage).not.toHaveBeenCalled();
  });

  it('disables every action, with the backend\'s reason, when the workspace cannot run machines', async () => {
    const reason = "the VM feature is disabled for workspace 'plain'; enable it in the workspace's settings";
    const client = fakeClient({
      getVms: () => ({ status: 'ok', workspace: false, available: false, reason, vms: [] }),
      loadVms: vi.fn(async () => ({ status: 'ok', workspace: false, available: false, reason, vms: [] })),
    });
    renderPanel(client);
    expect((await screen.findAllByText(reason)).length).toBeGreaterThanOrEqual(1);
    expect(screen.getByRole('button', { name: 'Create a machine' }).disabled).toBe(true);
    expect(screen.getByRole('button', { name: 'Start the selected machine' }).disabled).toBe(true);
  });
});

describe('VmPanel — what this host offers the machines', () => {
  it('says a machine of the host architecture will refuse to start when there is no KVM', async () => {
    // `specs/qemu-vms-specs.md` §0.2: the harness does not silently emulate the architecture it is
    // itself running on, so the panel says so — with the backend's own sentence, which names the host
    // architecture, the reason and the flag that asks for emulation.
    const sentence =
      'this machine is for x86_64, the architecture this x86_64 host\u2019s KVM accelerates, so it must run on KVM — /dev/kvm does not exist on this host; make KVM usable (the `kvm` module and this user\u2019s access to /dev/kvm), or start the harness with --vm-accel tcg to emulate it deliberately (far slower, and the guest cannot run machines of its own)';
    const client = fakeClient({
      getVms: () => ({ ...STATUS, kvm: false, kvm_reason: '/dev/kvm does not exist on this host', native_needs_kvm: sentence }),
      loadVms: vi.fn(async () => ({ ...STATUS, kvm: false, kvm_reason: '/dev/kvm does not exist on this host', native_needs_kvm: sentence })),
    });
    render(<VmPanel client={client} sessionId="s1" />);
    expect(await screen.findByText(sentence)).toBeInTheDocument();
  });

  it('says a guest cannot nest when this host has nested virtualization off', async () => {
    const reason = "this host's KVM has nested virtualization off (/sys/module/kvm_amd/parameters/nested = 0), so a guest cannot run machines of its own until it is enabled";
    const client = fakeClient({
      getVms: () => ({ ...STATUS, nested: false, nested_reason: reason }),
      loadVms: vi.fn(async () => ({ ...STATUS, nested: false, nested_reason: reason })),
    });
    render(<VmPanel client={client} sessionId="s1" />);
    expect(await screen.findByText(new RegExp(reason.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')))).toBeInTheDocument();
  });

  it('says nothing when KVM is usable and the guest can nest', async () => {
    render(<VmPanel client={fakeClient()} sessionId="s1" />);
    await screen.findByRole('list', { name: 'Machines' });
    expect(document.querySelector('.vmpanel__note')).toBeNull();
  });
});
