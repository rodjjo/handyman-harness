// The dialog that edits one machine's own settings (`specs/virtual-machine-front-end.md` → *The dialog
// that edits the VM settings*).
//
// What it edits is the machine's own definition — the **shared folder** (`specs/qemu-vms-specs.md`
// §3.8), the **keyboard layout its guest runs** (`§3.6.1`), the **installation image it takes from its
// workspace** (`§1.4`), its **TPM** (`§3.7`) and its **port mappings** (`§4.3`) — and every one of them
// is a fact of how the machine is *started*. The API refuses all of them while the machine runs, so the dialog says that, in
// the backend's own sentence, and disables the controls: a form whose only outcome is a refusal is worse
// than no form at all.
//
// The mappings are the one section that is **not** this dialog's alone: the create form defines them for
// a machine that does not exist yet, and this dialog edits the ones a machine has, so the table and its
// small modal live in `VmPortsField.jsx` and both surfaces use it (`§4.3`). What stays here is the
// machine's list, `Save`'s whole-list PATCH, and the **state** each mapping was last reported in.
//
// Only what the operator **changed** is sent. An absent field means "leave it alone" and an empty one
// means "clear it" (`share`, `installer_path`) — the difference the PATCH contract draws (`§3.3`) — and
// the port list goes whole, because the API replaces it rather than merging it (`§4.3`).

import { useEffect, useMemo, useState } from 'react';
import { formatBytes, isX86Arch } from './vm.js';
import VmPortsField, { portRows, portSpec } from './VmPortsField.jsx';

// The spelling helpers are the editor's (it is what writes and reads a mapping); they are re-exported
// here because this dialog was their first home, and callers import them from either.
export { portRows, portSpec, splitHost } from './VmPortsField.jsx';

/// The refusal the API itself answers with, so the dialog and the backend cannot disagree (`§3.3`).
/// The **name** is in the list because the machine answers to it on the workspace's network: a rename
/// under a running QEMU would leave every peer that resolved it with the old name until the next start.
function refusal(vm) {
  return `'${vm?.name ?? 'the machine'}' is running: stop it before changing its name, memory, CPUs, screen, TPM, keyboard, shared folder, port mappings or installation image`;
}

export default function VmEditModal({ client, sessionId, vm, onClose, onChanged }) {
  // A machine that is starting is still running as far as its argv is concerned: the API refuses both.
  const running = vm?.state === 'running' || vm?.state === 'starting';
  const [name, setName] = useState(() => String(vm?.name ?? ''));
  const [memory, setMemory] = useState(() => String(vm?.memory_mb ?? ''));
  const [cpus, setCpus] = useState(() => String(vm?.cpus ?? ''));
  const [keyboard, setKeyboard] = useState(() => String(vm?.keyboard ?? ''));
  const [share, setShare] = useState(() => String(vm?.share ?? ''));
  const [installerPath, setInstallerPath] = useState(() => String(vm?.installer_path ?? ''));
  const [rows, setRows] = useState(() => portRows(vm?.ports));
  const [diskGb, setDiskGb] = useState(() => String(vm?.disk_gb ?? ''));
  const [baseImageId, setBaseImageId] = useState('');
  const [tpm, setTpm] = useState(() => Boolean(vm?.tpm));
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [busy, setBusy] = useState(false);

  // The base disks this machine's next target disk may be overlaid from (`§1.2`), from the library:
  // the dialog never asks for an id nobody can look up.
  const bases = useMemo(
    () => (client?.getVmImages?.(sessionId)?.images ?? []).filter((image) => image.kind === 'base'),
    [client, sessionId],
  );

  // The TPM's two gates, in the backend's own terms (`§3.7`): this host has to have the emulator, and
  // the guest's bus has to be an x86 one (the guest sees QEMU's `tpm-tis`, a device the PC's bus
  // provides). The host's half is the reason the API already reports (`tpm_reason`); the arch's half is
  // `platform::tpm_support`'s sentence.
  const host = client?.getVms?.(sessionId) ?? null;
  const tpmGate = !host
    // The machine list carries the host's capabilities (`GET /api/vms` → `tpm`/`tpm_reason`): without it
    // there is nothing to vouch for, and saying "this host has no TPM emulator" would be a guess.
    ? "This host's TPM support is not known yet: the machine list has not been loaded."
    : host.tpm
      ? isX86Arch(vm?.arch)
        ? ''
        : `A TPM is offered on the x86 machines only (the guest would see QEMU's \`tpm-tis\`, which the PC's bus provides): this machine is ${vm?.arch}.`
      : String(host.tpm_reason || 'This host has no TPM emulator.');
  // Taking a TPM **away** is always allowed: the API refuses *giving* one the host or the bus cannot
  // carry, and a machine that already has one keeps it until somebody says otherwise. So the gate
  // disables the box only where it would be switched **on** — which is what the button this replaces
  // did, and why a machine whose host lost `swtpm` can still have its TPM removed.
  const tpmDisabled = running || busy || (!tpm && tpmGate !== '');
  const tpmTitle = running
    ? 'Stop the machine before changing its TPM: it is part of how QEMU is started'
    : tpmDisabled
      ? tpmGate
      : tpm && tpmGate !== ''
        ? // Already on where the host or the bus would not allow switching it on: the sentence about
          // taking it away lives here now, with the box it belongs to.
          'This machine already has one; taking it away is always allowed (§3.7).'
        : 'A TPM 2.0, emulated by the host, for a guest that asks for one';

  // Escape closes this dialog — **unless the ports editor's small modal is open**, which owns the key
  // while it is up (the editor closes itself). The overlay in the DOM is how this dialog knows, the same
  // way the old manager modal stepped aside for a confirmation.
  useEffect(() => {
    const onKey = (event) => {
      if (event.key !== 'Escape') return;
      if (document.querySelector('.vm-ports__overlay')) return;
      onClose?.();
    };
    window.addEventListener('keydown', onKey, true);
    return () => window.removeEventListener('keydown', onKey, true);
  }, [onClose]);

  // What the operator actually changed. An untouched field is **absent** (leave it alone); an emptied
  // one is `""` (clear it). The comparison is against what the machine has, which is why a dialog that
  // was opened and closed without typing sends nothing.
  const changes = useMemo(() => {
    const next = {};
    // The name is the one field that may be **emptied** and still be sent: the backend refuses a blank
    // one with a sentence, which is better than a dialog that silently keeps the old name.
    if (name.trim() !== String(vm?.name ?? '')) next.name = name.trim();
    if (memory.trim() !== '' && Number(memory) !== Number(vm?.memory_mb)) next.memory_mb = Number(memory);
    if (cpus.trim() !== '' && Number(cpus) !== Number(vm?.cpus)) next.cpus = Number(cpus);
    if (keyboard.trim() !== String(vm?.keyboard ?? '')) next.keyboard = keyboard.trim();
    if (share.trim() !== String(vm?.share ?? '')) next.share = share.trim();
    if (installerPath.trim() !== String(vm?.installer_path ?? '')) next.installer_path = installerPath.trim();
    if (tpm !== Boolean(vm?.tpm)) next.tpm = tpm;
    // The whole list at once: the API replaces `ports`, it does not merge it (`§4.3`).
    if (rows.map(portSpec).join('\n') !== portRows(vm?.ports).map(portSpec).join('\n')) {
      next.ports = rows.map(portSpec);
    }
    return next;
  }, [name, memory, cpus, keyboard, share, installerPath, tpm, rows, vm]);
  const dirty = Object.keys(changes).length > 0;

  /// Run one request and show the **backend's own sentence** when it refuses: it says which machine is
  /// running, which path is outside the workspace, or which keymap this host does not have — a second
  /// wording here would only hide the one that matters.
  const ask = async (promise, fallback, done = 'Saved.') => {
    setError('');
    setNotice('');
    setBusy(true);
    const result = await (promise?.catch?.(() => null) ?? Promise.resolve(null));
    setBusy(false);
    if (!result || result.status === 'error') {
      setError(result?.error || fallback);
      return null;
    }
    const saved = result.vm ?? vm;
    setNotice(done);
    onChanged?.(saved);
    return saved;
  };

  const save = async () => {
    if (running || !dirty) return;
    const saved = await ask(client?.updateVm?.(sessionId, vm?.id, changes), 'the machine could not be changed');
    // The rows become what the backend reports, so a mapping the manager normalized reads as it now is
    // — and the name too, so a trimmed one reads as it was stored.
    if (saved) {
      setRows(portRows(saved.ports));
      if (saved.name) setName(saved.name);
    }
  };

  const replaceDisk = async () => {
    const size = Number(diskGb);
    if (!Number.isFinite(size) || size <= 0) {
      setError('A target disk needs a size in GiB.');
      return;
    }
    const request = { sizeGb: size };
    if (baseImageId) request.baseImageId = baseImageId;
    await ask(
      client?.createVmDisk?.(sessionId, vm?.id, request),
      'the disk could not be created',
      vm?.disk_bytes ? 'The disk was replaced.' : 'The disk was created.',
    );
  };

  /// The editor hands the whole list back in the API spelling. The dialog is the one that knows what the
  /// manager last reported, so it **re-attaches each mapping's state by its own spec**: editing one row
  /// does not blank the others, and a row that changed (or is new) has none — it is not bound until the
  /// machine starts again (`§4.3`).
  const keepStates = (specs) =>
    specs.map((spec) => ({
      ...portRows([spec])[0],
      state: rows.find((row) => portSpec(row) === spec)?.state ?? '',
    }));


  return (
    <div className="modal-overlay" role="dialog" aria-modal="true" aria-label="Machine settings">
      <div className="modal modal--vm-edit">
        <header className="modal__header">
          <h2 className="modal__title">{vm?.name ? `${vm.name} — settings` : 'Machine settings'}</h2>
          <button type="button" className="modal__close" onClick={onClose} aria-label="Close the machine settings">×</button>
        </header>

        <div className="modal__body vm-edit__body">
          {running ? <p className="vm__form-note vm-edit__refusal">{refusal(vm)}</p> : null}

          <section className="vm-edit__section" aria-label="Name">
            <h3 className="vm-edit__title" title="What this machine is called here, and the name the workspace's other machines reach it by. Its id never changes.">
              Name
            </h3>
            <div className="vm-edit__row">
              <label className="vm__field">
                <span>Name</span>
                <input
                  aria-label="Machine name"
                  type="text"
                  value={name}
                  disabled={running}
                  onChange={(event) => setName(event.target.value)}
                />
              </label>
            </div>
          </section>

          <section className="vm-edit__section" aria-label="Disk">
            {/* The sentence that explained what a base image is is the heading's tooltip, and the one
                about destroying the current disk is the button's: the row itself keeps the one fact
                worth reading — the size the disk has now (`specs/virtual-machine-front-end.md`). */}
            <h3
              className="vm-edit__title"
              title="The guest writes to this disk — a base image is only its backing file."
            >
              Disk
            </h3>
            <p className="vm__form-note">
              Target disk: <strong>{formatBytes(vm?.disk_bytes)}</strong>
              {vm?.disk_gb ? ` (defined at ${vm.disk_gb} GB)` : ''}
            </p>
            <div className="vm-edit__row">
              <label className="vm__field">
                <span>Size (GB)</span>
                <input
                  aria-label="Target disk size in GB"
                  type="number"
                  min="1"
                  value={diskGb}
                  disabled={running || busy}
                  onChange={(event) => setDiskGb(event.target.value)}
                />
              </label>
              <label className="vm__field">
                <span>Base image</span>
                <select
                  aria-label="Base image for the disk"
                  title="The image this disk is overlaid from; an empty disk is used when none is chosen."
                  value={baseImageId}
                  disabled={running || busy}
                  onChange={(event) => setBaseImageId(event.target.value)}
                >
                  <option value="">an empty disk</option>
                  {bases.map((image) => (
                    <option key={image.id} value={image.id}>{image.name}</option>
                  ))}
                </select>
              </label>
              <button
                type="button"
                className="vm__create"
                title="Make the disk from the chosen base image, or empty; what is on it now is destroyed."
                onClick={replaceDisk}
                disabled={running || busy}
              >
                {vm?.disk_bytes ? 'Replace disk' : 'Create disk'}
              </button>
            </div>
          </section>

          <div className="vm-edit__grid">
            <section className="vm-edit__section" aria-label="CPU and RAM">
              <h3 className="vm-edit__title">CPU and RAM</h3>
              <div className="vm-edit__row">
                <label className="vm__field">
                  <span>Memory (MB)</span>
                  <input
                    aria-label="Memory in MB"
                    type="number"
                    min="128"
                    value={memory}
                    disabled={running || busy}
                    onChange={(event) => setMemory(event.target.value)}
                  />
                </label>
                <label className="vm__field">
                  <span>CPUs</span>
                  <input
                    aria-label="CPUs"
                    type="number"
                    min="1"
                    value={cpus}
                    disabled={running || busy}
                    onChange={(event) => setCpus(event.target.value)}
                  />
                </label>
              </div>
            </section>

            <section className="vm-edit__section" aria-label="Devices">
              <h3 className="vm-edit__title">Devices</h3>
              <label className="vm__field vm__field--check">
                <input
                  aria-label="TPM 2.0"
                  type="checkbox"
                  checked={tpm}
                  disabled={tpmDisabled}
                  title={tpmTitle}
                  onChange={(event) => setTpm(event.target.checked)}
                />
                <span>TPM 2.0</span>
              </label>
              {tpmDisabled && !running ? <p className="vm__form-note">{tpmGate}</p> : null}
            </section>

            <section className="vm-edit__section" aria-label="Guest">
              <h3 className="vm-edit__title">Guest</h3>
              <label className="vm__field">
                <span>Keyboard layout</span>
                <input
                  aria-label="Keyboard layout"
                  type="text"
                  placeholder="en-us"
                  title="The layout the guest runs, as a QEMU keymap name (en-us, pt-br, …); what is sent is the character you typed."
                  value={keyboard}
                  disabled={running || busy}
                  onChange={(event) => setKeyboard(event.target.value)}
                />
              </label>
            </section>
          </div>

          <div className="vm-edit__grid">
            <section className="vm-edit__section vm-edit__section--wide" aria-label="Sharing">
              <h3 className="vm-edit__title">Shared folder</h3>
              <label className="vm__field">
                <span>Folder in the workspace</span>
                <input
                  aria-label="Shared folder"
                  type="text"
                  placeholder="none — like share"
                  title="A folder in this machine's workspace, mounted read-write in the guest over 9p (empty means no host files); in the guest: mount -t 9p -o trans=virtio,version=9p2000.L hostshare /mnt/host"
                  value={share}
                  disabled={running || busy}
                  onChange={(event) => setShare(event.target.value)}
                />
              </label>
            </section>

            <section className="vm-edit__section vm-edit__section--wide" aria-label="Installation medium">
              <h3 className="vm-edit__title">Installation image</h3>
              <label className="vm__field">
                <span>Image in the workspace</span>
                <input
                  aria-label="Installation image"
                  type="text"
                  placeholder="the recipe's medium"
                  title="A file in this machine's workspace to install from instead of the recipe's medium; it must exist when the machine starts."
                  value={installerPath}
                  disabled={running || busy}
                  onChange={(event) => setInstallerPath(event.target.value)}
                />
              </label>
            </section>
          </div>

          <VmPortsField
            ports={rows}
            onChange={(specs) => setRows(keepStates(specs))}
            disabled={running || busy}
          />

          {error ? <p className="modal__error" role="alert">{error}</p> : null}
        </div>

        <footer className="modal__footer">
          <span className="vm-edit__notice" role="status">{notice}</span>
          <button type="button" className="modal__cancel" onClick={onClose}>Close</button>
          <button type="button" className="vm__create" onClick={save} disabled={running || busy || !dirty}>
            Save
          </button>
        </footer>
      </div>

    </div>
  );
}
