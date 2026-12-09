// Everything the harness knows about one machine, in one place (`specs/virtual-machine-front-end.md` →
// *The dialog that shows the VM info*).
//
// It is **read-only and has no client**: it renders the status the panel already holds, so it makes no
// request of its own and has nothing to save. What it is for is the two things a row in a list cannot
// show — **why a port mapping is not there** (`specs/qemu-vms-specs.md` §4.3: a taken host port is a
// status row, not a failed start, and the row carries the OS's own reason) and **why the machine is not
// running** (§9: the manager's sentence, with the machine's last words kept behind it).
//
// Two rules run through the whole file. Every value an operator reads is a `<dt>`/`<dd>` pair whose
// value carries its label as its accessible name — so a test (or a screen reader) asks for "Memory" or
// "Disk on the host" instead of matching whatever text happens to be there. And a field the machine
// does not carry reads as an em dash, never as `null`/`undefined`: the same answer `formatBytes` gives
// for a disk that has no size yet (`./vm.js`).
//
// The status is `harness_qemu::VmStatus` (`internal_libs/harness-qemu/src/definition.rs`), which is
// what `/api/vms` returns per machine; `machine` and `created` are shown when the status carries them
// and read as an em dash until then.

import { useEffect } from 'react';
import { failureOutput, failureReason, formatBytes, formatNetwork, formatPorts, vmMedia } from './vm.js';

/// What a row shows when the machine does not carry the field at all: an em dash, so "this machine has
/// none" reads as an answer rather than as a hole in the dialog.
function dash(value) {
  if (value === null || value === undefined) return '—';
  const text = String(value).trim();
  return text === '' ? '—' : text;
}

/// A number with its unit, or the same em dash. The units are the backend's own (`MiB` for memory,
/// `GiB` for the target disk's virtual size); the disk's **real** size is the one figure converted for
/// reading, because that is the one an operator compares against the base image it overlays (§1.2).
function measure(value, unit) {
  return value === null || value === undefined ? '—' : `${value} ${unit}`;
}

/// One label/value row of a category.
function Row({ label, value }) {
  return (
    <div className="vm-info__row">
      <dt className="vm-info__term">{label}</dt>
      <dd className="vm-info__value" aria-label={label}>
        {value}
      </dd>
    </div>
  );
}

/// One category: a heading, and the rows under it. A `<section>` with a name is a landmark, so each
/// group is reachable as one and not only by eye.
function Category({ title, children }) {
  return (
    <section className="vm-info__category" aria-label={title}>
      <h3 className="vm-info__heading">{title}</h3>
      {children}
    </section>
  );
}

/// Whether a mapping's state is a failure (§4.3). The state *is* the reason — `failed: cannot bind
/// 127.0.0.1:2222: Address already in use` — because that is the sentence the operator came for.
function refused(state) {
  return /^failed/i.test(String(state ?? ''));
}

export default function VmInfoModal({ vm, onClose }) {
  // Escape closes the dialog, like every other modal here. The listener is on the **capture** phase and
  // stops the event, so a keystroke meant for this dialog cannot also reach whatever is behind it (the
  // machine panel is a dialog too).
  useEffect(() => {
    const onKey = (event) => {
      if (event.key === 'Escape') {
        event.stopPropagation();
        onClose?.();
      }
    };
    window.addEventListener('keydown', onKey, true);
    return () => window.removeEventListener('keydown', onKey, true);
  }, [onClose]);

  if (!vm) return null;

  const ports = Array.isArray(vm.ports) ? vm.ports : [];
  const network = formatNetwork(vm);
  const reason = vm.error === null || vm.error === undefined ? '' : failureReason(vm.error);
  const output = vm.error === null || vm.error === undefined ? '' : failureOutput(vm.error);

  return (
    <div
      className="modal-overlay modal-overlay--vm-info"
      role="dialog"
      aria-modal="true"
      aria-label="Machine information"
    >
      <div className="modal modal--vm-info">
        {/* The way out sits in the header, **outside** `.modal__body` — the region that scrolls. This
            dialog is opened precisely because its content overflows, so a close control inside the body
            would be the one thing guaranteed to be scrolled away. */}
        <header className="modal__header">
          <h2 className="modal__title">Machine information</h2>
          <button
            type="button"
            className="modal__close"
            onClick={onClose}
            aria-label="Close the machine information"
          >
            ×
          </button>
        </header>

        <div className="modal__body vm-info__body">
          <Category title="Identity">
            <dl className="vm-info__rows">
              <Row label="Name" value={dash(vm.name)} />
              <Row label="Id" value={dash(vm.id)} />
              <Row label="State" value={dash(vm.state)} />
              <Row label="Architecture" value={dash(vm.arch)} />
              <Row label="Machine type" value={dash(vm.machine)} />
              <Row label="Created" value={dash(vm.created)} />
              {/* What it boots (`§1.4`, `§1.5`): the summary first, then the three fields behind it —
                  a machine may name a base image *and* keep the installation medium it was installed
                  from, and the workspace image is the one that wins when all of them are set. */}
              <Row label="Media" value={vmMedia(vm)} />
              <Row label="Base image" value={dash(vm.image)} />
              <Row label="Installer" value={dash(vm.installer)} />
              <Row label="Workspace installation image" value={dash(vm.installer_path)} />
            </dl>
          </Category>

          <Category title="Resources">
            <dl className="vm-info__rows">
              <Row label="Memory" value={measure(vm.memory_mb, 'MiB')} />
              <Row label="CPUs" value={dash(vm.cpus)} />
              <Row label="Disk size" value={measure(vm.disk_gb, 'GiB')} />
              <Row label="Disk on the host" value={formatBytes(vm.disk_bytes)} />
              <Row label="TPM 2.0" value={vm.tpm === undefined || vm.tpm === null ? '—' : vm.tpm ? 'yes' : 'no'} />
            </dl>
          </Category>

          <Category title="Runtime">
            <dl className="vm-info__rows">
              <Row label="Accelerator" value={dash(vm.accel)} />
              <Row label="Network" value={dash(vm.network)} />
              <Row label="IPv4 address" value={dash(vm.ip)} />
              <Row label="IPv6 address" value={dash(vm.ip6)} />
              <Row label="Shared folder" value={dash(vm.share)} />
              <Row label="Keyboard layout" value={dash(vm.keyboard)} />
            </dl>

            {/* The mappings as a table, because the state is the column an operator opens this for: a
                `failed` row carries the OS's reason, and a machine can be running with one (§4.3). */}
            <h4 className="vm-info__subheading">Port mappings</h4>
            {ports.length === 0 ? (
              <p className="vm-info__empty" aria-label="Port mappings">
                {formatPorts(ports)}
              </p>
            ) : (
              <table className="vm-info__ports" aria-label="Port mappings">
                <thead>
                  <tr>
                    <th scope="col">Host</th>
                    <th scope="col">In the guest</th>
                    <th scope="col">Protocol</th>
                    <th scope="col">State</th>
                  </tr>
                </thead>
                <tbody>
                  {ports.map((port, index) => (
                    <tr
                      key={`${port?.host ?? 'port'}-${index}`}
                      className={refused(port?.state) ? 'vm-info__port--failed' : undefined}
                    >
                      <td>{dash(port?.host)}</td>
                      <td>{dash(port?.to)}</td>
                      <td>{dash(port?.proto)}</td>
                      <td>{dash(port?.state)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
          </Category>

          {/* The network's own counters, when the machine has a network of ours to report on (§4.7).
              Absent for a stopped machine, so the category is absent rather than empty. */}
          {network ? (
            <Category title="Network detail">
              <p className="vm-info__network">{network}</p>
            </Category>
          ) : null}

          {/* Why it is not running (`§9`): the manager's sentence, and — when the note carries them —
              the machine's own last words, kept verbatim because they are what QEMU actually said. */}
          {reason !== '' || output !== '' ? (
            <Category title="Failure">
              <p className="vm-info__failure">{dash(reason)}</p>
              {output ? (
                <pre className="vm-info__log" aria-label="Machine output">
                  {output}
                </pre>
              ) : null}
            </Category>
          ) : null}
        </div>
      </div>
    </div>
  );
}
