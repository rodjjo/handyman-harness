import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, within } from '@testing-library/react';
import VmInfoModal from '../src/VmInfoModal.jsx';

/**
 * The dialog that shows one machine's information (`specs/virtual-machine-front-end.md` → *The dialog
 * that shows the VM info*): every category, the values an operator opens it for — a port mapping that
 * could not bind (`specs/qemu-vms-specs.md` §4.3) and a failure with the machine's own log tail (§9) —
 * an em dash where the machine has nothing, and a way out that does not scroll away.
 *
 * The fixture is the shape `/api/vms` returns per machine (`harness_qemu::VmStatus`), so the dialog is
 * exercised against the objects it is actually handed.
 */

afterEach(cleanup);

/// Why a machine is not running as the manager writes it (§9): the sentence, then the machine's own
/// last words behind the marker `failureReason`/`failureOutput` split on (`./vm.js`).
const FAILED_ERROR =
  'the machine exited with status 1; the last output was: ' +
  'qemu-system-x86_64: -drive file=/ws/disk.qcow2: Could not open backing file: Image is not in qcow2 format';

/// A machine with everything a status can carry, including the two things this dialog exists for.
const FULL = {
  id: 'vm-1',
  name: 'web',
  state: 'running',
  arch: 'x86_64',
  machine: 'q35',
  created: '2026-09-21',
  image: 'debian-13-base',
  installer: null,
  installer_path: 'isos/autoinstall.iso',
  memory_mb: 2048,
  cpus: 4,
  disk_gb: 20,
  accel: 'kvm',
  network: 'socket',
  display: 'vnc',
  tpm: true,
  share: 'share/project-x',
  keyboard: 'pt-br',
  ip: '10.177.0.4',
  ip6: 'fe80::aabb:ccff:fe00:1122',
  ports: [
    { host: '127.0.0.1:2222', to: 22, proto: 'tcp', state: 'mapped' },
    { host: '0.0.0.0:8080', to: 80, proto: 'tcp', state: 'failed: cannot bind 0.0.0.0:8080: Address already in use' },
    { host: '127.0.0.1:5353', to: 53, proto: 'udp', state: 'pending' },
  ],
  disk_bytes: 3 * 1024 ** 3,
  error: FAILED_ERROR,
  network_detail: {
    mode: 'socket',
    ip: '10.177.0.4',
    ip6: 'fe80::aabb:ccff:fe00:1122',
    mac: '52:54:00:aa:bb:cc',
    isolation: 'per-workspace',
    relay: {
      ra_sent: 2,
      ns_answered: 3,
      na_sent: 2,
      ptb_sent: 1,
      nat: { total: 3, tcp: 2, udp: 1, outbound: 2, inbound: 1, packets: 12, bytes: 4096 },
    },
    ports: [],
  },
};

/// The same machine with nothing optional: a stopped guest that never had a network of its own, no
/// share, no mappings and no failure. `machine`/`created` are absent on purpose — a `VmStatus` does not
/// carry them yet, and the dialog has to answer for that the same way it answers for any other gap.
const BARE = {
  id: 'vm-2',
  name: 'bare',
  state: 'stopped',
  arch: 'aarch64',
  memory_mb: 1024,
  cpus: 1,
  disk_gb: 4,
  display: 'vnc',
  tpm: false,
  keyboard: 'en-us',
  disk_bytes: 0,
  ports: [],
  error: null,
};

describe('VmInfoModal', () => {
  it('shows every category, and the machine values an operator opens it for', () => {
    render(<VmInfoModal vm={FULL} onClose={vi.fn()} />);

    // The categories are the spec's "grouped in categories", each of them a landmark.
    for (const title of ['Identity', 'Resources', 'Runtime', 'Network detail', 'Failure']) {
      expect(screen.getByRole('heading', { name: title })).toBeTruthy();
    }

    // Identity: what the machine is, and what it boots. `vmMedia` prefers the workspace image over the
    // medium the recipe named (`specs/qemu-vms-specs.md` §1.4), and the fields behind it are still shown.
    expect(screen.getByLabelText('Name')).toHaveTextContent('web');
    expect(screen.getByLabelText('Id')).toHaveTextContent('vm-1');
    expect(screen.getByLabelText('State')).toHaveTextContent('running');
    expect(screen.getByLabelText('Architecture')).toHaveTextContent('x86_64');
    expect(screen.getByLabelText('Machine type')).toHaveTextContent('q35');
    expect(screen.getByLabelText('Created')).toHaveTextContent('2026-09-21');
    expect(screen.getByLabelText('Media')).toHaveTextContent('isos/autoinstall.iso');
    expect(screen.getByLabelText('Base image')).toHaveTextContent('debian-13-base');
    expect(screen.getByLabelText('Installer')).toHaveTextContent('—');

    // Resources: the sizes the machine was defined with, its disk as it actually is on the host, and the
    // TPM as a person reads it.
    expect(screen.getByLabelText('Memory')).toHaveTextContent('2048 MiB');
    expect(screen.getByLabelText('CPUs')).toHaveTextContent('4');
    expect(screen.getByLabelText('Disk size')).toHaveTextContent('20 GiB');
    expect(screen.getByLabelText('Disk on the host')).toHaveTextContent('3.0 GiB');
    expect(screen.getByLabelText('TPM 2.0')).toHaveTextContent('yes');

    // Runtime: where the machine is and what it was given.
    expect(screen.getByLabelText('Accelerator')).toHaveTextContent('kvm');
    expect(screen.getByLabelText('Network')).toHaveTextContent('socket');
    expect(screen.getByLabelText('IPv4 address')).toHaveTextContent('10.177.0.4');
    expect(screen.getByLabelText('IPv6 address')).toHaveTextContent('fe80::aabb:ccff:fe00:1122');
    expect(screen.getByLabelText('Shared folder')).toHaveTextContent('share/project-x');
    expect(screen.getByLabelText('Keyboard layout')).toHaveTextContent('pt-br');

    // **The mappings, with the failed one's own reason** (§4.3): a taken host port is a row, not a
    // machine that fails to start, so the dialog is where the operator finds out which one it was.
    const ports = screen.getByRole('table', { name: 'Port mappings' });
    expect(within(ports).getByText('127.0.0.1:2222')).toBeTruthy();
    expect(within(ports).getByText('mapped')).toBeTruthy();
    expect(within(ports).getByText(/failed: cannot bind 0\.0\.0\.0:8080: Address already in use/)).toBeTruthy();
    expect(within(ports).getByText('pending')).toBeTruthy();
    expect(within(ports).getAllByRole('row')).toHaveLength(4); // the header and the three mappings

    // The network's own counters are the one-line summary the helper builds (§4.7).
    expect(screen.getByLabelText('Network detail')).toHaveTextContent(
      'nat 3 (tcp 2/udp 1, in 1/out 2, 12 pkts/4096 B)',
    );

    // The failure: the manager's sentence, and the machine's own last words behind it (§9).
    expect(screen.getByLabelText('Failure')).toHaveTextContent('the machine exited with status 1');
    const log = screen.getByLabelText('Machine output');
    expect(log.tagName).toBe('PRE');
    expect(log).toHaveTextContent('Could not open backing file: Image is not in qcow2 format');
  });

  it('reads an em dash where the machine has nothing, and shows no failure category', () => {
    render(<VmInfoModal vm={BARE} onClose={vi.fn()} />);

    // Every field the status does not carry — including `machine` and `created`, which it never carries
    // today — answers with the same em dash rather than `null`/`undefined` or an empty row.
    for (const label of [
      'Machine type',
      'Created',
      'Base image',
      'Installer',
      'Workspace installation image',
      'Accelerator',
      'Network',
      'IPv4 address',
      'IPv6 address',
      'Shared folder',
      'Disk on the host',
    ]) {
      expect(screen.getByLabelText(label)).toHaveTextContent('—');
    }
    expect(screen.getByLabelText('Media')).toHaveTextContent('no media');
    expect(screen.getByLabelText('TPM 2.0')).toHaveTextContent('no');
    expect(screen.getByLabelText('Memory')).toHaveTextContent('1024 MiB');
    expect(screen.getByLabelText('Keyboard layout')).toHaveTextContent('en-us');

    // A machine with no mappings says so; a stopped one has no relay to report, and nothing to explain.
    expect(screen.getByLabelText('Port mappings')).toHaveTextContent('no ports');
    expect(screen.queryByRole('table', { name: 'Port mappings' })).toBeNull();
    expect(screen.queryByRole('heading', { name: 'Network detail' })).toBeNull();
    expect(screen.queryByRole('heading', { name: 'Failure' })).toBeNull();
    expect(screen.queryByLabelText('Machine output')).toBeNull();
  });

  it('closes on Escape and on the close control, which sits outside the scrolling body', () => {
    const onClose = vi.fn();
    const { container } = render(<VmInfoModal vm={BARE} onClose={onClose} />);

    // The region that scrolls is `.modal__body`, and the way out is not in it: the control lives in the
    // header, so a dialog whose content overflows can always be dismissed.
    const body = container.querySelector('.modal__body');
    const header = container.querySelector('.modal__header');
    const close = screen.getByRole('button', { name: 'Close the machine information' });
    expect(body.contains(close)).toBe(false);
    expect(header.contains(close)).toBe(true);

    fireEvent.keyDown(window, { key: 'Escape' });
    expect(onClose).toHaveBeenCalledTimes(1);

    fireEvent.click(close);
    expect(onClose).toHaveBeenCalledTimes(2);
  });

  it('stops the Escape it handles, so a dialog behind this one does not close with it', () => {
    // A keystroke inside this dialog is handled in the capture phase and stopped there: the machine
    // panel this dialog is opened from is a dialog too, and both closing on one Escape would take the
    // operator further back than they asked for.
    const onClose = vi.fn();
    const behind = vi.fn();
    document.addEventListener('keydown', behind);
    render(<VmInfoModal vm={BARE} onClose={onClose} />);

    fireEvent.keyDown(screen.getByRole('button', { name: 'Close the machine information' }), { key: 'Escape' });

    expect(onClose).toHaveBeenCalledTimes(1);
    expect(behind).not.toHaveBeenCalled();
    document.removeEventListener('keydown', behind);
  });
});
