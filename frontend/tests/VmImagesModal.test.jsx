import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor, act } from '@testing-library/react';
import VmImagesModal, { shortSha } from '../src/VmImagesModal.jsx';
import { HarnessClient } from '../src/client.js';

/**
 * The media library's **form** (`specs/virtual-machine-front-end.md`): the three doors into a new
 * item — the raw-body **upload** with its determinate progress bar, the **download** from an `http(s)`
 * address with the progress the backend streams, and the **import** of a path already on the machine
 * that runs the harness — plus, when the panel asks for one item, the editor that patches its
 * **metadata** without replacing the disk (`specs/qemu-vms-specs.md` §1.5). The library list and its
 * add/edit/remove toolbar are the Virtual machines tab's, so every case here goes through the props:
 * `editImageId` decides which form it is.
 */

const SESSION = 'sess-1';
const GiB = 1024 ** 3;

const IMAGES = {
  status: 'ok',
  images: [
    {
      id: 'base-1',
      name: 'debian-13-base',
      kind: 'base',
      arch: 'x86_64',
      machine: 'q35',
      format: 'qcow2',
      size: 3 * GiB,
      virtual_size: 20 * GiB,
      sha256: 'a'.repeat(64),
      firmware: null,
      boot: null,
      in_use_by: ['debian'],
      notes: 'a ready-made install',
    },
    {
      id: 'iso-1',
      name: 'alpine-virt.iso',
      kind: 'installer',
      arch: 'aarch64',
      machine: 'virt',
      format: 'raw',
      size: 200 * 1024 ** 2,
      virtual_size: null,
      sha256: 'b'.repeat(64),
      firmware: null,
      boot: null,
      in_use_by: [],
      notes: null,
    },
  ],
};

/// What this host's QEMU can run: the picker's source (`GET /api/vm-architectures`).
const ARCHITECTURES = {
  status: 'ok',
  architectures: [
    { arch: 'x86_64', binary: 'qemu-system-x86_64', machine: 'q35', present: true },
    { arch: 'aarch64', binary: 'qemu-system-aarch64', machine: 'virt', present: true },
    { arch: 'riscv64', binary: 'qemu-system-riscv64', machine: 'virt', present: false },
  ],
};

function fakeClient(overrides = {}) {
  return {
    subscribe: () => () => {},
    getVmImages: () => IMAGES,
    loadVmImages: vi.fn(async () => IMAGES),
    loadVmArchitectures: vi.fn(async () => ARCHITECTURES),
    // The boards this host's QEMU offers, per architecture (`-machine help`): the Machine type field is
    // a select over them, so it needs the same answer the recipes dialog does.
    loadVmMachineTypes: vi.fn(async (sessionId, arch) => ({
      status: 'ok',
      arch,
      machines: arch === 'aarch64' ? ['raspi3b', 'virt'] : ['microvm', 'pc', 'q35'],
      error: null,
    })),
    deleteVmImage: vi.fn(async () => ({ status: 'ok' })),
    uploadVmImage: vi.fn(async () => ({ status: 'ok', image: { id: 'img-3' } })),
    downloadVmImage: vi.fn(async () => ({ status: 'ok', image: { id: 'img-4' } })),
    addVmImage: vi.fn(async () => ({ status: 'ok', image: { id: 'img-5' } })),
    updateVmImage: vi.fn(async () => ({ status: 'ok', image: { ...IMAGES.images[1] } })),
    ...overrides,
  };
}

/// The architecture picker fills from `GET /api/vm-architectures`: choosing a value before its
/// options have arrived is a no-op on a `<select>` that does not have it yet.
async function architecturesReady() {
  await waitFor(() => expect(screen.getByLabelText('New image architecture').options.length).toBeGreaterThan(1));
}

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe('VmImagesModal helpers', () => {
  it('shortens a checksum without pretending it is the whole one', () => {
    expect(shortSha('a'.repeat(64))).toBe('aaaaaaaaaaaa…');
    expect(shortSha('short')).toBe('short');
    expect(shortSha(null)).toBe('—');
  });
});

describe('VmImagesModal', () => {
  it('opens on the upload door, with the other two a click away and no list of its own', async () => {
    // No `editImageId` is the panel's *Add*: the three doors, the fields they share, and no list, no
    // toolbar and no mode switch — there is nothing to select or delete from here.
    const client = fakeClient();
    render(<VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} />);

    // The upload door is the one open, and it is the only one with its own field.
    expect(screen.getByLabelText('Image file')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Upload' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Upload a file' }).getAttribute('aria-pressed')).toBe('true');
    expect(screen.queryByLabelText('Image URL')).toBeNull();
    expect(screen.queryByLabelText('Host path')).toBeNull();
    // The fields every door shares are here once, and they are the *new item's* — not the editor's.
    expect(screen.getByLabelText('New image kind')).toBeTruthy();
    expect(screen.getByLabelText('New image name')).toBeTruthy();
    expect(screen.getByLabelText('New image format')).toBeTruthy();
    expect(screen.queryByLabelText('Image name')).toBeNull();
    // Nothing of the panel's list is repeated in a dialog.
    expect(screen.queryByRole('toolbar')).toBeNull();
    expect(screen.queryByRole('button', { name: 'Remove' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Save details' })).toBeNull();
    // The architecture picker still comes from the backend.
    await waitFor(() => expect(client.loadVmArchitectures).toHaveBeenCalledWith(SESSION));
  });

  it('moves between the three doors without losing what has been typed', async () => {
    // One draft behind all three: the name and kind are not a property of *where the bytes come from*,
    // so an operator who starts typing, then remembers the file is already on the machine, keeps it.
    const client = fakeClient();
    render(<VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await architecturesReady();

    fireEvent.change(screen.getByLabelText('New image name'), { target: { value: 'debian-13' } });
    fireEvent.change(screen.getByLabelText('New image kind'), { target: { value: 'base' } });

    fireEvent.click(screen.getByRole('button', { name: 'Download from a URL' }));
    expect(screen.getByLabelText('New image name').value).toBe('debian-13');
    expect(screen.getByLabelText('New image kind').value).toBe('base');
    expect(screen.getByLabelText('Image URL')).toBeTruthy();
    expect(screen.queryByLabelText('Image file')).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: 'Import from a path' }));
    expect(screen.getByLabelText('New image name').value).toBe('debian-13');
    expect(screen.getByLabelText('Host path')).toBeTruthy();
    expect(screen.queryByLabelText('Image URL')).toBeNull();
    // The verb follows the door, so the button always says what it will do.
    expect(screen.getByRole('button', { name: 'Import' })).toBeTruthy();
  });

  it('uploads the raw bytes with a determinate progress bar', async () => {
    let report;
    let finish;
    const uploadVmImage = vi.fn(({ onProgress }) => new Promise((resolve) => {
      report = onProgress;
      finish = () => resolve({ status: 'ok', image: { id: 'img-3', name: 'debian' } });
    }));
    const client = fakeClient({ uploadVmImage });
    render(<VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} />);

    fireEvent.change(screen.getByLabelText('New image kind'), { target: { value: 'installer' } });
    fireEvent.change(screen.getByLabelText('Image file'), {
      target: { files: [new File(['bytes'], 'debian.iso')] },
    });
    // The name defaults to the file's, minus the extension.
    expect(screen.getByLabelText('New image name').value).toBe('debian');
    // The architecture is chosen from what this host can run, not typed.
    await architecturesReady();
    fireEvent.change(screen.getByLabelText('New image architecture'), { target: { value: 'aarch64' } });

    fireEvent.click(screen.getByRole('button', { name: 'Upload' }));
    await waitFor(() => expect(uploadVmImage).toHaveBeenCalled());
    expect(uploadVmImage.mock.calls[0][0]).toMatchObject({
      sessionId: SESSION,
      kind: 'installer',
      name: 'debian',
      arch: 'aarch64',
    });

    act(() => report(0.5));
    expect(screen.getByLabelText('Upload progress').getAttribute('value')).toBe('0.5');
    expect(screen.getByRole('button', { name: 'Uploading…' })).toBeTruthy();

    await act(async () => finish());
    await waitFor(() => expect(screen.getByLabelText('Upload progress').getAttribute('value')).toBe('1'));
  });

  it('shows the server sentence when an upload is refused', async () => {
    const client = fakeClient({
      uploadVmImage: vi.fn(async () => ({ status: 'error', error: 'the image is larger than the free space' })),
    });
    render(<VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} />);

    fireEvent.change(screen.getByLabelText('Image file'), {
      target: { files: [new File(['x'], 'big.iso')] },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Upload' }));

    expect(await screen.findByRole('alert')).toHaveTextContent('the image is larger than the free space');
    expect(screen.getByLabelText('Image file')).toBeTruthy();
  });

  it('tells the panel after an upload, so its own list can reload', async () => {
    const client = fakeClient();
    const onChanged = vi.fn();
    render(<VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} onChanged={onChanged} />);

    fireEvent.change(screen.getByLabelText('Image file'), { target: { files: [new File(['x'], 'debian.iso')] } });
    fireEvent.click(screen.getByRole('button', { name: 'Upload' }));

    await waitFor(() => expect(onChanged).toHaveBeenCalledTimes(1));
    expect(await screen.findByRole('status')).toHaveTextContent('Uploaded');
    // The form is still the upload form: the list is the panel's, and it is the one that changed.
    expect(screen.getByLabelText('Image file')).toBeTruthy();
  });

  it('downloads from a URL, with the progress the backend streams', async () => {
    // The server fetches, so the operator's progress is the *answer's* stream: the bar is the
    // origin's own length and the line under it is the origin's own bytes.
    let report;
    let finish;
    const downloadVmImage = vi.fn(({ onProgress }) => new Promise((resolve) => {
      report = onProgress;
      finish = () => resolve({ status: 'ok', image: { id: 'img-4', name: 'noble-server-cloudimg-amd64' } });
    }));
    const client = fakeClient({ downloadVmImage });
    const onChanged = vi.fn();
    render(<VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} onChanged={onChanged} />);

    fireEvent.click(screen.getByRole('button', { name: 'Download from a URL' }));
    fireEvent.change(screen.getByLabelText('New image kind'), { target: { value: 'base' } });
    fireEvent.change(screen.getByLabelText('New image format'), { target: { value: 'qcow2' } });
    fireEvent.change(screen.getByLabelText('Image URL'), {
      target: { value: 'https://cloud-images.ubuntu.com/noble/current/noble-server-cloudimg-amd64.img?token=abc' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Download' }));

    await waitFor(() => expect(downloadVmImage).toHaveBeenCalled());
    // The name is suggested from the address — its last segment, without the query and without the
    // extension — and the rest of the draft rides along.
    expect(downloadVmImage.mock.calls[0][0]).toMatchObject({
      sessionId: SESSION,
      kind: 'base',
      format: 'qcow2',
      url: 'https://cloud-images.ubuntu.com/noble/current/noble-server-cloudimg-amd64.img?token=abc',
      name: 'noble-server-cloudimg-amd64',
    });

    act(() => report({ received: 512 * 1024 ** 2, total: 2 * 1024 ** 3 }));
    const bar = screen.getByLabelText('Download progress');
    expect(bar.getAttribute('value')).toBe(String(512 * 1024 ** 2));
    expect(bar.getAttribute('max')).toBe(String(2 * 1024 ** 3));
    expect(screen.getByRole('status')).toHaveTextContent('512 MiB of 2.0 GiB');
    expect(screen.getByRole('button', { name: 'Downloading…' })).toBeTruthy();

    await act(async () => finish());
    await waitFor(() => expect(onChanged).toHaveBeenCalledTimes(1));
    expect(await screen.findByRole('status')).toHaveTextContent('Downloaded noble-server-cloudimg-amd64');
    // The address is cleared, so a second click is not the same download again.
    expect(screen.getByLabelText('Image URL').value).toBe('');
  });

  it('leaves the download bar indeterminate when the address reports no length', async () => {
    // An origin that sends no `Content-Length` cannot be estimated: a bar that invented a fraction
    // would be a lie, so the bar is the platform's indeterminate one and the line counts what arrived.
    let report;
    const downloadVmImage = vi.fn(({ onProgress }) => new Promise(() => {
      report = onProgress;
    }));
    const client = fakeClient({ downloadVmImage });
    render(<VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} />);

    fireEvent.click(screen.getByRole('button', { name: 'Download from a URL' }));
    fireEvent.change(screen.getByLabelText('Image URL'), { target: { value: 'http://mirror.local/alpine.iso' } });
    fireEvent.click(screen.getByRole('button', { name: 'Download' }));
    await waitFor(() => expect(downloadVmImage).toHaveBeenCalled());

    // Before the first line: it says what it is doing, not a made-up zero.
    expect(screen.getByRole('status')).toHaveTextContent('asking the address');
    act(() => report({ received: 1024, total: null }));
    const bar = screen.getByLabelText('Download progress');
    expect(bar.hasAttribute('value')).toBe(false, 'no length, no fraction');
    expect(screen.getByRole('status')).toHaveTextContent('1.0 KiB downloaded');
  });

  it('shows the backend sentence when the download is refused', async () => {
    // A refusal that arrives before the stream (`HTTP 400`) is the ordinary error shape, and the
    // backend's sentence is the one the operator reads.
    const client = fakeClient({
      downloadVmImage: vi.fn(async () => ({ status: 'error', error: "'ftp://x/y.iso' is a ftp URL: an image is fetched over http or https" })),
    });
    render(<VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} />);

    fireEvent.click(screen.getByRole('button', { name: 'Download from a URL' }));
    // With no address at all, the dialog says so itself rather than asking the server.
    fireEvent.click(screen.getByRole('button', { name: 'Download' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('needs an http(s) address');

    fireEvent.change(screen.getByLabelText('Image URL'), { target: { value: 'ftp://x/y.iso' } });
    fireEvent.click(screen.getByRole('button', { name: 'Download' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('an image is fetched over http or https');
    // The address is still there to correct, and no bar is left behind.
    expect(screen.getByLabelText('Image URL').value).toBe('ftp://x/y.iso');
    expect(screen.queryByLabelText('Download progress')).toBeNull();
  });

  it('imports a file already on this machine, by its path', async () => {
    // The door the operator asked back: the file is on the machine that runs the harness, so the
    // bytes never travel — the backend copies it into the library and hashes it.
    const client = fakeClient({
      addVmImage: vi.fn(async () => ({ status: 'ok', image: { id: 'img-5', name: 'debian-13' } })),
    });
    const onChanged = vi.fn();
    render(<VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} onChanged={onChanged} />);

    fireEvent.click(screen.getByRole('button', { name: 'Import from a path' }));
    expect(screen.getByRole('button', { name: 'Import' })).toBeTruthy();
    fireEvent.change(screen.getByLabelText('New image kind'), { target: { value: 'base' } });
    await architecturesReady();
    fireEvent.change(screen.getByLabelText('New image architecture'), { target: { value: 'x86_64' } });
    // The name is suggested from the path's last segment, without the extension.
    fireEvent.change(screen.getByLabelText('Host path'), { target: { value: '/var/lib/vm-images/debian-13.qcow2' } });
    fireEvent.click(screen.getByRole('button', { name: 'Import' }));

    await waitFor(() => expect(client.addVmImage).toHaveBeenCalled());
    expect(client.addVmImage.mock.calls[0][0]).toBe(SESSION);
    expect(client.addVmImage.mock.calls[0][1]).toMatchObject({
      kind: 'base',
      arch: 'x86_64',
      name: 'debian-13',
      path: '/var/lib/vm-images/debian-13.qcow2',
    });
    expect(await screen.findByRole('status')).toHaveTextContent('Imported debian-13');
    expect(onChanged).toHaveBeenCalledTimes(1);
    expect(screen.getByLabelText('Host path').value).toBe('');

    // With no path, the dialog refuses before the request; a refusal from the backend is shown too.
    fireEvent.click(screen.getByRole('button', { name: 'Import' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('needs the path of a file on this machine');
    client.addVmImage.mockResolvedValueOnce({ status: 'error', error: "'/nope.qcow2' is not a file" });
    fireEvent.change(screen.getByLabelText('Host path'), { target: { value: '/nope.qcow2' } });
    fireEvent.click(screen.getByRole('button', { name: 'Import' }));
    expect(await screen.findByRole('alert')).toHaveTextContent("'/nope.qcow2' is not a file");
  });

  it('offers the architectures this host can run, and names the ones it cannot', async () => {
    const client = fakeClient();
    render(<VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} />);

    // The picker comes from the backend, and offers what this host can actually run.
    await waitFor(() => expect(client.loadVmArchitectures).toHaveBeenCalledWith(SESSION));
    await waitFor(() => expect(screen.getByLabelText('New image architecture').options.length).toBeGreaterThan(1));
    const select = screen.getByLabelText('New image architecture');
    const options = Array.from(select.options).map((option) => option.value);
    expect(options).toEqual(['', 'x86_64', 'aarch64', 'riscv64']);
    // The binaries this host has are offered; the one it does not is disabled *and* says why.
    expect(select.options[1].disabled).toBe(false);
    expect(select.options[2].disabled).toBe(false);
    expect(select.options[3].disabled).toBe(true);
    expect(select.options[3].textContent).toContain('not installed (qemu-system-riscv64)');
    expect(select.value).toBe('', 'nothing is declared until the operator says so');
    // What this host can run is the picker's tooltip now, not a paragraph under it: the form keeps
    // its space for fields (the operator's *"any explanation can be tool tip"*).
    expect(select.getAttribute('title')).toMatch(/Runnable here: x86_64, aarch64/);
  });

  it('carries the machine type an image wants, which is how a Pi image says it is one', async () => {
    const client = fakeClient();
    render(<VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} />);

    // Nothing is assumed when the operator leaves it empty…
    expect(screen.getByLabelText('New image machine type').value).toBe('');
    // …and the board is a **choice from this host's QEMU**, offered for the architecture the form is on:
    // an image without one has no list under it, which is why the architecture comes first.
    await architecturesReady();
    fireEvent.change(screen.getByLabelText('New image architecture'), { target: { value: 'aarch64' } });
    fireEvent.change(screen.getByLabelText('Image file'), { target: { files: [new File(['x'], 'raspios.img')] } });
    await waitFor(() =>
      expect([...screen.getByLabelText('New image machine type').options].map((option) => option.value)).toContain('raspi3b'),
    );
    fireEvent.change(screen.getByLabelText('New image machine type'), { target: { value: 'raspi3b' } });
    fireEvent.click(screen.getByRole('button', { name: 'Upload' }));
    await waitFor(() => expect(client.uploadVmImage).toHaveBeenCalled());
    expect(client.uploadVmImage.mock.calls[0][0]).toMatchObject({ machine: 'raspi3b' });
  });

  it("chooses the image's board from the architecture's QEMU, and resets it when the architecture moves", async () => {
    // The operator's rule for both dialogs: *"the field machine is supposed to be a combobox where the
    // user can select … the user should not type, should select"*. The choices are this host's
    // `-machine help` for the architecture the form is on, and a board belongs to an architecture — so
    // moving the picker cannot leave one behind, and the item's own board is still selectable when this
    // host's QEMU does not list it.
    const client = fakeClient();
    const { container } = render(<VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await architecturesReady();

    // No architecture, no boards: the field offers only the platform's default, and says so.
    const field = screen.getByLabelText('New image machine type');
    expect(field.tagName).toBe('SELECT');
    expect([...field.options].map((option) => option.value)).toEqual(['']);
    expect(field.getAttribute('title')).toMatch(/Pick an architecture first/);

    fireEvent.change(screen.getByLabelText('New image architecture'), { target: { value: 'aarch64' } });
    await waitFor(() =>
      expect([...field.options].map((option) => option.value)).toEqual(['', 'raspi3b', 'virt']),
    );
    // The default option says which board "no board named" means for that architecture.
    expect(field.options[0].textContent).toBe('the platform’s default (virt)');
    expect(client.loadVmMachineTypes).toHaveBeenCalledWith(SESSION, 'aarch64');
    fireEvent.change(field, { target: { value: 'raspi3b' } });
    expect(field.value).toBe('raspi3b');

    // Moving to another architecture drops the board with it: `raspi3b` on x86_64 is not a machine.
    fireEvent.change(screen.getByLabelText('New image architecture'), { target: { value: 'x86_64' } });
    await waitFor(() =>
      expect([...field.options].map((option) => option.value)).toEqual(['', 'microvm', 'pc', 'q35']),
    );
    expect(field.value).toBe('');
    expect(container.querySelectorAll('datalist')).toHaveLength(0, 'nothing is typed: there is no text widget');
  });

  it('patches the metadata of the item the panel asked to edit, without touching the disk', async () => {
    // §1.5: *"set name and other info of the image without replacing the disk"*. `editImageId` is the
    // edit form — filled from the library item — and not one uploading component is in it.
    const client = fakeClient();
    const onChanged = vi.fn();
    render(
      <VmImagesModal
        client={client}
        sessionId={SESSION}
        onClose={vi.fn()}
        onChanged={onChanged}
        editImageId="iso-1"
      />,
    );

    await waitFor(() => expect(screen.getByLabelText('Image name').value).toBe('alpine-virt.iso'));
    expect(screen.getByLabelText('Image architecture').value).toBe('aarch64');
    expect(screen.getByLabelText('Image machine type').value).toBe('virt');
    expect(screen.getByLabelText('Image machine type').tagName).toBe('SELECT', 'chosen, never typed');
    expect(screen.queryByLabelText('Image file')).toBeNull();
    expect(screen.queryByLabelText('Host path')).toBeNull();
    expect(screen.queryByRole('button', { name: 'Upload' })).toBeNull();

    fireEvent.change(screen.getByLabelText('Image name'), { target: { value: 'alpine-virt-netinst.iso' } });
    // The list for the item's own architecture (aarch64): the boards this host's QEMU offers.
    await waitFor(() =>
      expect([...screen.getByLabelText('Image machine type').options].map((option) => option.value)).toEqual([
        '',
        'raspi3b',
        'virt',
      ]),
    );
    fireEvent.change(screen.getByLabelText('Image machine type'), { target: { value: 'raspi3b' } });
    fireEvent.change(screen.getByLabelText('Image notes'), { target: { value: 'renamed by hand' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save details' }));

    await waitFor(() =>
      expect(client.updateVmImage).toHaveBeenCalledWith(SESSION, 'iso-1', {
        name: 'alpine-virt-netinst.iso',
        notes: 'renamed by hand',
        // The item's own kind rides along: the form always says what the item is, so a correction and a
        // name change are one save.
        kind: 'installer',
        arch: 'aarch64',
        machine: 'raspi3b',
        format: 'raw',
      }),
    );
    // The library is re-read, the panel is told and the form says so — it stays open, like the
    // machine editor beside it.
    await waitFor(() => expect(onChanged).toHaveBeenCalled());
    await waitFor(() => expect(client.loadVmImages.mock.calls.length).toBeGreaterThan(1));
    expect(await screen.findByRole('status')).toHaveTextContent('Saved');
    expect(screen.getByLabelText('Image name')).toBeTruthy();
  });

  it('corrects the kind of an image the upload got wrong, and drops a size it cannot carry', async () => {
    // The operator's *"I can define the upload type … I need to be able to change this when editing an
    // VM image."* A raw `.img` is valid media as a base disk *and* as an installer, so an upload can set
    // the wrong kind and the library accepts it: the form offers the kind, and the size — a base disk's
    // property alone — goes with it.
    const client = fakeClient();
    render(
      <VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} editImageId="base-1" />,
    );

    await waitFor(() => expect(screen.getByLabelText('Image name').value).toBe('debian-13-base'));
    expect(screen.getByLabelText('Image kind').value).toBe('base');
    expect(screen.getByLabelText('Image virtual size').value).toBe(String(20 * GiB));

    // Picking installer clears the size as it goes: an installer is optical media, not a disk.
    fireEvent.change(screen.getByLabelText('Image kind'), { target: { value: 'installer' } });
    expect(screen.queryByLabelText('Image virtual size')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Save details' }));

    await waitFor(() =>
      expect(client.updateVmImage).toHaveBeenCalledWith(SESSION, 'base-1', {
        name: 'debian-13-base',
        notes: 'a ready-made install',
        kind: 'installer',
        arch: 'x86_64',
        machine: 'q35',
        format: 'qcow2',
      }),
    );
    // No `virtual_size` at all — an absent field means "leave it alone", which is why the correction is
    // cleared here instead of being left for the backend to drop.
    expect(client.updateVmImage.mock.calls[0][2]).not.toHaveProperty('virtual_size');

    // Cancel puts the form back to what the item is.
    // The save is still settling here; Cancel is disabled until it does, so a slower runner would
    // ignore the click and leave the draft on "installer". Wait for the button before clicking it.
    await waitFor(() => expect(screen.getByRole('button', { name: 'Cancel' })).toBeEnabled());
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(screen.getByLabelText('Image kind').value).toBe('base');
    expect(screen.getByLabelText('Image virtual size').value).toBe(String(20 * GiB));
  });

  it('refuses a nameless edit before asking the backend', async () => {
    const client = fakeClient();
    render(<VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} editImageId="iso-1" />);
    await waitFor(() => expect(screen.getByLabelText('Image name').value).toBe('alpine-virt.iso'));

    fireEvent.change(screen.getByLabelText('Image name'), { target: { value: '  ' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save details' }));

    expect(client.updateVmImage).not.toHaveBeenCalled();
    expect((await screen.findByRole('alert')).textContent).toContain('needs a name');
  });

  it('patches through the API when the client has no updateVmImage yet', async () => {
    // `client.updateVmImage` is being added beside this dialog; until it lands the same PATCH goes out
    // same-origin, so the edit form is not a dead end.
    const client = fakeClient({ updateVmImage: undefined });
    const fetchMock = vi.fn(async () => ({
      status: 200,
      json: async () => ({ status: 'ok', image: { id: 'iso-1' } }),
    }));
    vi.stubGlobal('fetch', fetchMock);
    render(<VmImagesModal client={client} sessionId={SESSION} onClose={vi.fn()} editImageId="iso-1" />);
    await waitFor(() => expect(screen.getByLabelText('Image name').value).toBe('alpine-virt.iso'));

    fireEvent.change(screen.getByLabelText('Image name'), { target: { value: 'renamed.iso' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save details' }));

    await waitFor(() => expect(fetchMock).toHaveBeenCalled());
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe('/api/vm-images/iso-1');
    expect(init.method).toBe('PATCH');
    expect(JSON.parse(init.body)).toMatchObject({
      session_id: SESSION,
      name: 'renamed.iso',
      arch: 'aarch64',
      // The correction rides the same request, so a build without the client method can still fix a
      // kind the upload got wrong.
      kind: 'installer',
    });
  });

  it('discards what was typed with Cancel, and closes on Escape', async () => {
    const client = fakeClient();
    const onClose = vi.fn();
    render(<VmImagesModal client={client} sessionId={SESSION} onClose={onClose} editImageId="iso-1" />);
    await waitFor(() => expect(screen.getByLabelText('Image name').value).toBe('alpine-virt.iso'));

    // *Cancel* is a discard, not a close: the form goes back to the item's values.
    fireEvent.change(screen.getByLabelText('Image name'), { target: { value: 'Typed over it' } });
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(screen.getByLabelText('Image name').value).toBe('alpine-virt.iso');
    expect(onClose).not.toHaveBeenCalled();

    fireEvent.keyDown(window, { key: 'Escape' });
    expect(onClose).toHaveBeenCalled();
  });
});

describe("the download's streamed contract", () => {
  it('parses the NDJSON lines the backend streams, through the real client', async () => {
    // `POST /api/vm-images/download` answers `application/x-ndjson`: progress lines while the server
    // fetches, then exactly one verdict. The form's bar is only as good as this parse, so the contract
    // is pinned against the real client with a real stream — including a final line with no newline.
    const encoder = new TextEncoder();
    const frame = (value) => encoder.encode(`${JSON.stringify(value)}\n`);
    const client = new HarnessClient({
      fetchImpl: async () => ({
        ok: true,
        status: 200,
        body: new ReadableStream({
          start(controller) {
            controller.enqueue(frame({ state: 'downloading', received: 0, total: 4096 }));
            controller.enqueue(frame({ state: 'downloading', received: 2048, total: 4096 }));
            controller.enqueue(encoder.encode(JSON.stringify({ state: 'done', status: 'ok', image: { id: 'img-9' } })));
            controller.close();
          },
        }),
      }),
    });
    const seen = [];
    const result = await client.downloadVmImage({
      sessionId: SESSION,
      url: 'http://mirror.local/alpine.iso',
      kind: 'installer',
      name: 'alpine',
      onProgress: (value) => seen.push(value),
    });
    expect(result).toMatchObject({ status: 'ok', image: { id: 'img-9' } });
    expect(seen).toEqual([
      { received: 0, total: 4096 },
      { received: 2048, total: 4096 },
    ]);
  });

  it('turns the verdict line into an error when the fetch itself fails', async () => {
    // A failure the network produced has no HTTP status left to change, so it is a line: the client
    // hands it back as the error the dialog shows, not as a thrown exception.
    const encoder = new TextEncoder();
    const client = new HarnessClient({
      fetchImpl: async () => ({
        ok: true,
        status: 200,
        body: new ReadableStream({
          start(controller) {
            controller.enqueue(encoder.encode('{"state":"downloading","received":10,"total":null}\n'));
            controller.enqueue(encoder.encode('{"state":"error","status":"error","error":"\'http://x\' answered HTTP 404"}\n'));
            controller.close();
          },
        }),
      }),
    });
    const result = await client.downloadVmImage({ sessionId: SESSION, url: 'http://x/y.iso', kind: 'installer', name: 'y' });
    expect(result.status).toBe('error');
    expect(result.error).toContain('404');
  });

  it('reads the refusal body when the request never becomes a stream', async () => {
    // The `400`s — no url, a non-http scheme, an id already in the library — are ordinary error bodies.
    const client = new HarnessClient({
      fetchImpl: async () => ({
        ok: false,
        status: 400,
        json: async () => ({ status: 'error', error: 'url is required: name the http(s) address to download' }),
      }),
    });
    const result = await client.downloadVmImage({ sessionId: SESSION, url: '', kind: 'installer', name: 'y' });
    expect(result).toMatchObject({ status: 'error', error: 'url is required: name the http(s) address to download' });
  });
});
