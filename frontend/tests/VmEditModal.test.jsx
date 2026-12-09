import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor, within } from '@testing-library/react';

import VmEditModal, { portRows, portSpec, splitHost } from '../src/VmEditModal.jsx';

/**
 * The dialog that edits one machine's own settings (`specs/virtual-machine-front-end.md` → *The dialog
 * that edits the VM settings*).
 *
 * Two things are worth pinning beyond the fields themselves. The **ports table** is the shape the spec
 * asks for — a row per mapping, its state from the manager, and a small modal that writes one — and it
 * sends the **list spelling** the API documents (`2222:22`, `0.0.0.0:8080:80`, `5353:53/udp`), not the
 * long form a textarea would have carried. And **only what changed is sent**: an absent field means
 * "leave it alone" while an empty one means "clear it", which is the difference between a dialog that
 * cannot lose a machine's share and one that quietly drops it on every save.
 */

const SESSION = 'session-1';

/// A stopped machine with all four declarations set, and three mappings — one of each state a manager
/// reports (`pending`, `mapped`, `failed: …`), because the state column is the table's whole point.
const STOPPED = {
  id: 'vm-2',
  name: 'alpine',
  state: 'stopped',
  arch: 'x86_64',
  tpm: false,
  memory_mb: 1024,
  cpus: 1,
  disk_gb: 4,
  disk_bytes: 192 * 1024,
  keyboard: 'pt-br',
  share: 'share/project-x',
  installer_path: 'isos/autoinstall.iso',
  ports: [
    { host: '127.0.0.1:2222', to: 22, proto: 'tcp', state: 'pending' },
    { host: '0.0.0.0:8080', to: 80, proto: 'tcp', state: 'mapped' },
    { host: '127.0.0.1:5353', to: 53, proto: 'udp', state: 'failed: cannot bind 127.0.0.1:5353' },
  ],
};

const RUNNING = { ...STOPPED, state: 'running' };

const IMAGES = {
  status: 'ok',
  images: [
    { id: 'base-1', name: 'debian-13-base', kind: 'base', arch: 'x86_64', format: 'qcow2' },
    { id: 'iso-1', name: 'alpine-virt.iso', kind: 'installer', arch: 'x86_64', format: 'raw' },
  ],
};

function fakeClient(overrides = {}) {
  return {
    // `tpm: true` is this host having `swtpm` (`§3.7`): the switch is offered, and the reason is empty.
    getVms: () => ({ status: 'ok', tpm: true, tpm_reason: '' }),
    getVmImages: () => IMAGES,
    loadVmImages: vi.fn(async () => IMAGES),
    // The answer a real PATCH gives: the machine, with what was changed applied to it.
    updateVm: vi.fn(async (sessionId, vmId, changes) => ({ status: 'ok', vm: { ...STOPPED, id: vmId, ...changes } })),
    createVmDisk: vi.fn(async () => ({ status: 'ok', vm: { ...STOPPED, disk_gb: 40 } })),
    ...overrides,
  };
}

function show(vm = STOPPED, client = fakeClient()) {
  const onClose = vi.fn();
  const onChanged = vi.fn();
  render(<VmEditModal client={client} sessionId={SESSION} vm={vm} onClose={onClose} onChanged={onChanged} />);
  return { client, onClose, onChanged };
}

const portsTable = () => screen.getByRole('table', { name: 'Ports' });

afterEach(cleanup);

describe('VmEditModal — the mappings table', () => {
  it('shows the machine\'s mappings with the state the manager reports', () => {
    show();
    const rows = within(portsTable()).getAllByRole('row');
    expect(rows).toHaveLength(4); // the header and three mappings
    expect(within(portsTable()).getByText('127.0.0.1:2222')).toBeTruthy();
    expect(within(portsTable()).getByText('22')).toBeTruthy();
    expect(within(portsTable()).getByText('pending')).toBeTruthy();
    expect(within(portsTable()).getByText('mapped')).toBeTruthy();
    expect(within(portsTable()).getByText('failed: cannot bind 127.0.0.1:5353')).toBeTruthy();
  });

  it('adds a mapping in the small modal, which opens on loopback with TCP', async () => {
    const { client } = show();
    fireEvent.click(screen.getByLabelText('Add a port mapping'));

    // §4.3: a bare port is loopback, so the *default* is the safe side — and the transport is a
    // dropdown of the two the API carries, not a word to mistype.
    expect(screen.getByLabelText('Bind address').value).toBe('127.0.0.1');
    const protocol = screen.getByLabelText('Protocol');
    expect(protocol.value).toBe('tcp');
    expect(within(protocol).getByRole('option', { name: 'TCP' })).toBeTruthy();
    expect(within(protocol).getByRole('option', { name: 'UDP' })).toBeTruthy();

    fireEvent.change(screen.getByLabelText('Host port'), { target: { value: '18080' } });
    fireEvent.change(screen.getByLabelText('Guest port'), { target: { value: '8080' } });
    fireEvent.change(protocol, { target: { value: 'udp' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save mapping' }));

    // The row, not the table: `udp` is in two rows once this one is added, and the interesting question
    // is what the *new* row says.
    const added = within(portsTable()).getByText('127.0.0.1:18080').closest('tr');
    expect(within(added).getByText('8080')).toBeTruthy();
    expect(within(added).getByText('udp')).toBeTruthy();
    expect(within(added).getByText('pending')).toBeTruthy(); // nothing is bound before the machine runs

    // Saving sends the whole list, in the list spelling: loopback bare, `tcp` implied, `/udp` marked.
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() =>
      expect(client.updateVm).toHaveBeenCalledWith(SESSION, 'vm-2', {
        ports: ['2222:22', '0.0.0.0:8080:80', '5353:53/udp', '18080:8080/udp'],
      }),
    );
  });

  it('edits a row in the small modal, prefilled with what the row holds', async () => {
    const { client } = show();
    fireEvent.click(screen.getByLabelText('Edit 127.0.0.1:2222:22/tcp'));
    expect(screen.getByLabelText('Bind address').value).toBe('127.0.0.1');
    expect(screen.getByLabelText('Host port').value).toBe('2222');
    expect(screen.getByLabelText('Guest port').value).toBe('22');

    fireEvent.change(screen.getByLabelText('Guest port'), { target: { value: '2022' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save mapping' }));
    expect(within(portsTable()).getByText('2022')).toBeTruthy();
    expect(within(portsTable()).queryByText('22')).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() =>
      expect(client.updateVm).toHaveBeenCalledWith(SESSION, 'vm-2', {
        ports: ['2222:2022', '0.0.0.0:8080:80', '5353:53/udp'],
      }),
    );
  });

  it('deletes a row, and sends what is left', async () => {
    const { client } = show();
    fireEvent.click(screen.getByLabelText('Delete 0.0.0.0:8080:80/tcp'));
    expect(within(portsTable()).queryByText('0.0.0.0:8080')).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() =>
      expect(client.updateVm).toHaveBeenCalledWith(SESSION, 'vm-2', { ports: ['2222:22', '5353:53/udp'] }),
    );
  });

  it('refuses a row with no host port or no guest port, without troubling the backend', async () => {
    const { client } = show();
    fireEvent.click(screen.getByLabelText('Add a port mapping'));
    fireEvent.change(screen.getByLabelText('Host port'), { target: { value: '18080' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save mapping' }));
    expect(screen.getByRole('alert')).toHaveTextContent('A mapping needs a host port and a guest port.');
    expect(screen.getByLabelText('Bind address')).toBeTruthy(); // the small modal is still open
    expect(client.updateVm).not.toHaveBeenCalled();
  });

  it('writes the documented list spelling, whatever the row holds', () => {
    expect(portSpec({ address: '127.0.0.1', host: '2222', guest: '22', proto: 'tcp' })).toBe('2222:22');
    expect(portSpec({ address: '0.0.0.0', host: '8080', guest: '80', proto: 'tcp' })).toBe('0.0.0.0:8080:80');
    expect(portSpec({ address: '127.0.0.1', host: '5353', guest: '53', proto: 'udp' })).toBe('5353:53/udp');
    // A definition's own spelling reads back the same way, so a PATCH response can be shown as rows.
    expect(portRows(['0.0.0.0:8080:80', '5353:53/udp', '2222:22'])).toEqual([
      { key: 'spec-0-0.0.0.0:8080:80', address: '0.0.0.0', host: '8080', guest: '80', proto: 'tcp', state: '' },
      { key: 'spec-1-5353:53/udp', address: '', host: '5353', guest: '53', proto: 'udp', state: '' },
      { key: 'spec-2-2222:22', address: '', host: '2222', guest: '22', proto: 'tcp', state: '' },
    ]);
    // An IPv6 bind keeps its brackets, on both sides of the round trip.
    expect(splitHost('[::1]:2222')).toEqual({ address: '[::1]', port: '2222' });
    expect(portSpec({ address: '[::1]', host: '2222', guest: '22', proto: 'tcp' })).toBe('[::1]:2222:22');
  });
});

describe('VmEditModal — the machine\'s own settings', () => {
  it('renames the machine, sending the trimmed name and nothing else', async () => {
    // §3.3: the name is the operator's label — and the name the workspace's network publishes — while
    // the id is what every disk, console socket and lease hangs off. The dialog edits the first and
    // never the second, and only when it changed.
    const { client, onChanged } = show();
    const field = screen.getByRole('textbox', { name: 'Machine name' });
    expect(field.value).toBe('alpine');

    fireEvent.change(field, { target: { value: '  alpine-test  ' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(client.updateVm).toHaveBeenCalledTimes(1));
    expect(client.updateVm.mock.calls[0][1]).toBe('vm-2');
    expect(client.updateVm.mock.calls[0][2]).toEqual({ name: 'alpine-test' });
    // The panel is told what the backend stored, so the row behind the dialog renames with it.
    await waitFor(() => expect(onChanged).toHaveBeenCalled());
    expect(onChanged.mock.calls[0][0].name).toBe('alpine-test');
  });

  it('leaves the name alone when it is not touched', async () => {
    const { client } = show();
    fireEvent.change(screen.getByLabelText('CPUs'), { target: { value: '2' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(client.updateVm).toHaveBeenCalled());
    expect(client.updateVm.mock.calls[0][2]).not.toHaveProperty('name');
  });

  it('sends only what changed: an emptied folder clears it, an untouched field is absent', async () => {
    const { client, onChanged } = show();
    fireEvent.change(screen.getByLabelText('Shared folder'), { target: { value: '' } });
    fireEvent.change(screen.getByLabelText('Memory in MB'), { target: { value: '2048' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    // Exactly these two: the keyboard, the installation image and the mappings were not touched, so
    // they are not in the body at all (the API reads an absent field as "leave it alone").
    await waitFor(() => expect(client.updateVm).toHaveBeenCalledWith(SESSION, 'vm-2', { memory_mb: 2048, share: '' }));
    // …and the panel is handed the saved machine, which is how it refreshes what it shows.
    await waitFor(() => expect(onChanged).toHaveBeenCalledWith(expect.objectContaining({ memory_mb: 2048, share: '' })));
  });

  it('edits the guest\'s keyboard layout and clears its workspace installation image', async () => {
    const { client } = show();
    fireEvent.change(screen.getByLabelText('Keyboard layout'), { target: { value: 'en-us' } });
    fireEvent.change(screen.getByLabelText('Installation image'), { target: { value: '' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    // An empty installation image is a *sentence*: fall back on the medium the recipe names (§1.4).
    await waitFor(() =>
      expect(client.updateVm).toHaveBeenCalledWith(SESSION, 'vm-2', { keyboard: 'en-us', installer_path: '' }),
    );
  });

  it('replaces the target disk, and names the base image when one is chosen', async () => {
    const { client, onChanged } = show();
    fireEvent.change(screen.getByLabelText('Target disk size in GB'), { target: { value: '40' } });
    fireEvent.click(screen.getByRole('button', { name: 'Replace disk' }));
    await waitFor(() => expect(client.createVmDisk).toHaveBeenCalledWith(SESSION, 'vm-2', { sizeGb: 40 }));

    fireEvent.change(screen.getByLabelText('Base image for the disk'), { target: { value: 'base-1' } });
    fireEvent.click(screen.getByRole('button', { name: 'Replace disk' }));
    await waitFor(() =>
      expect(client.createVmDisk).toHaveBeenLastCalledWith(SESSION, 'vm-2', { sizeGb: 40, baseImageId: 'base-1' }),
    );
    // The panel is told, so it can refresh what it shows (`onChanged` is how it learns).
    await waitFor(() => expect(onChanged).toHaveBeenCalled());
  });

  it('tells the panel after a save, and shows the backend\'s own sentence when one is refused', async () => {
    const refusal = "'alpine' is running: stop it before changing its name, memory, CPUs, screen, TPM, keyboard, shared folder, port mappings or installation image";
    const client = fakeClient({ updateVm: vi.fn(async () => ({ status: 'error', error: refusal })) });
    const { onChanged } = show(STOPPED, client);
    fireEvent.change(screen.getByLabelText('Memory in MB'), { target: { value: '2048' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    expect(await screen.findByRole('alert')).toHaveTextContent(refusal);
    expect(onChanged).not.toHaveBeenCalled();
  });
});

describe('VmEditModal — explanations are tooltips, not paragraphs', () => {
  it('puts each explanation on the control it describes, and leaves the state in the open', () => {
    // The operator asked for the explanation labels to go and become tool tips, keeping the dialog's
    // space for the fields. What an explanation said now rides on the control it explains; what is
    // **state** — the disk the machine has, and the refusal that says why nothing can be changed —
    // stays readable without a hover, because a tooltip would hide the reason an operator cannot act.
    show(RUNNING);

    // The prose paragraphs are gone from the document…
    expect(screen.queryByText(/QEMU keymap name/)).toBeNull();
    expect(screen.queryByText(/instead of the recipe's medium/)).toBeNull();
    expect(screen.queryByText(/mount -t 9p/)).toBeNull();

    // …and the same meaning is the owning control's tooltip.
    expect(screen.getByLabelText('Keyboard layout').getAttribute('title')).toMatch(/keymap name/);
    const share = screen.getByLabelText('Shared folder');
    expect(share.getAttribute('title')).toMatch(/over 9p/);
    expect(share.getAttribute('title')).toMatch(/mount -t 9p -o trans=virtio,version=9p2000\.L/);
    expect(screen.getByLabelText('Installation image').getAttribute('title')).toMatch(/recipe's medium/);
    expect(screen.getByLabelText('Base image for the disk').getAttribute('title')).toMatch(/overlaid from/);
    expect(screen.getByRole('heading', { name: 'Disk' }).getAttribute('title')).toMatch(/backing file/);
    expect(screen.getByRole('button', { name: 'Replace disk' }).getAttribute('title')).toMatch(/destroyed/);

    // The state stays in the open: the disk it has now, and the backend's own refusal.
    expect(screen.getByText(/Target disk:/)).toBeTruthy();
    expect(screen.getByText(/'alpine' is running: stop it before changing its name, memory/)).toBeTruthy();
  });
});

describe('VmEditModal — the TPM switch', () => {
  it('switches a TPM on, and sends that and nothing else', async () => {
    const { client } = show();
    const box = screen.getByLabelText('TPM 2.0');
    expect(box).not.toBeChecked();
    expect(box).not.toBeDisabled(); // this host has `swtpm`, and the guest is x86

    fireEvent.click(box);
    expect(box).toBeChecked();
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    // Exactly the device: no memory, no paths and no mappings travel with it.
    await waitFor(() => expect(client.updateVm).toHaveBeenCalledWith(SESSION, 'vm-2', { tpm: true }));
  });

  it('shows a machine that has one as checked, and takes it away again', async () => {
    const { client } = show({ ...STOPPED, tpm: true });
    const box = screen.getByLabelText('TPM 2.0');
    expect(box).toBeChecked();
    fireEvent.click(box);
    expect(box).not.toBeChecked();
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(client.updateVm).toHaveBeenCalledWith(SESSION, 'vm-2', { tpm: false }));
  });

  it('refuses to switch one on where this host has no emulator, and says why', () => {
    const reason = 'this host has no swtpm (install the `swtpm` package to give a machine a TPM)';
    show({ ...STOPPED, tpm: false }, fakeClient({ getVms: () => ({ status: 'ok', tpm: false, tpm_reason: reason }) }));
    const box = screen.getByLabelText('TPM 2.0');
    expect(box).toBeDisabled();
    expect(box.getAttribute('title')).toBe(reason);
    expect(screen.getByText(reason)).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled(); // nothing changed: nothing to send
  });

  it('says so rather than guessing when the host\'s capabilities are not loaded', () => {
    // `GET /api/vms` is what carries `tpm`/`tpm_reason`; a dialog opened before it arrives would
    // otherwise claim the host has no emulator, which is a different — and false — sentence.
    show({ ...STOPPED, tpm: false }, fakeClient({ getVms: () => null }));
    const box = screen.getByLabelText('TPM 2.0');
    expect(box).toBeDisabled();
    expect(box.getAttribute('title')).toContain('not known yet');
    expect(screen.getByText(/not known yet/)).toBeTruthy();
  });

  it('refuses to switch one on for a guest whose bus cannot carry `tpm-tis`', () => {
    show({ ...STOPPED, arch: 'aarch64', tpm: false });
    const box = screen.getByLabelText('TPM 2.0');
    expect(box).toBeDisabled();
    expect(box.getAttribute('title')).toContain('x86 machines only');
    expect(box.getAttribute('title')).toContain('aarch64');
    expect(screen.getByText(/x86 machines only/)).toBeTruthy();
  });

  it('still lets a TPM be taken away where one can no longer be given', async () => {
    // §3.7, and the half the old button got right: the API refuses *giving* a TPM the host or the bus
    // cannot carry, and never refuses taking one away — so a machine whose host lost `swtpm` (or whose
    // definition was hand-edited onto a non-x86 guest) must still be cleanable up.
    const client = fakeClient({ getVms: () => ({ status: 'ok', tpm: false, tpm_reason: 'this host has no swtpm' }) });
    show({ ...STOPPED, tpm: true }, client);
    const box = screen.getByLabelText('TPM 2.0');
    expect(box).toBeChecked();
    expect(box).not.toBeDisabled();
    fireEvent.click(box);
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(client.updateVm).toHaveBeenCalledWith(SESSION, 'vm-2', { tpm: false }));
  });
});

describe('VmEditModal — a running machine', () => {
  it('says why nothing can change, and offers no editable field', () => {
    show(RUNNING);
    expect(
      screen.getByText(/'alpine' is running: stop it before changing its name, memory, CPUs, screen, TPM, keyboard, shared folder, port mappings or installation image/),
    ).toBeTruthy();
    expect(screen.getByRole('textbox', { name: 'Machine name' })).toBeDisabled();
    expect(screen.getByLabelText('Memory in MB')).toBeDisabled();
    expect(screen.getByLabelText('CPUs')).toBeDisabled();
    expect(screen.getByLabelText('Shared folder')).toBeDisabled();
    expect(screen.getByLabelText('Installation image')).toBeDisabled();
    expect(screen.getByLabelText('Keyboard layout')).toBeDisabled();
    // The mappings are read-only too: their listeners are bound when the machine starts (§4.3).
    expect(screen.getByLabelText('Add a port mapping')).toBeDisabled();
    expect(screen.getByLabelText('Edit 127.0.0.1:2222:22/tcp')).toBeDisabled();
    expect(screen.getByLabelText('Delete 127.0.0.1:2222:22/tcp')).toBeDisabled();
    expect(screen.getByLabelText('Target disk size in GB')).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled();
  });

  it('shows the TPM switch as disabled too, like every other device', () => {
    show(RUNNING);
    expect(screen.getByLabelText('TPM 2.0')).toBeDisabled();
  });

  it('refuses a rename with the sentence the API answers with', () => {
    // The workspace's other machines know this one by its name (`vm-<name>`), so a rename waits for a
    // stop — and the dialog says the backend's own words rather than a second wording of its own.
    show(RUNNING);
    expect(screen.getByRole('textbox', { name: 'Machine name' })).toBeDisabled();
    expect(screen.getByText(/stop it before changing its name/)).toBeTruthy();
  });

  it('Escape closes the small modal and leaves the dialog open; Escape again closes it', () => {
    const { onClose } = show();
    fireEvent.click(screen.getByLabelText('Add a port mapping'));
    expect(screen.getByLabelText('Bind address')).toBeTruthy();

    fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.queryByLabelText('Bind address')).toBeNull();
    expect(onClose).not.toHaveBeenCalled();

    fireEvent.keyDown(window, { key: 'Escape' });
    expect(onClose).toHaveBeenCalled();
  });
});
