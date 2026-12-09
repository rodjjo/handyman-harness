// The **port mappings editor** (`specs/qemu-vms-specs.md` §4.3; `specs/virtual-machine-front-end.md` →
// *The dialog that edits the VM settings*): a table of a machine's mappings — the host side it is
// reached at, the guest's port, the transport, and the state the manager reports — with a **small modal**
// to add or edit one.
//
// It is one component because the spec's port configuration is one thing in two places: the create form
// defines mappings for a machine that does not exist yet, and the settings dialog edits the mappings of
// one that does. They differ only in what they can know, and that is the caller's business:
//
// - **The caller owns the list.** `ports` is whatever it has — the definition's spelling
//   (`['2222:22', '0.0.0.0:8080:80', '5353:53/udp']`, which is what a create form holds) or the status's
//   objects (`{ host, to, proto, state }`) — and `onChange` is handed the **whole list in the API
//   spelling** after any add, edit or delete, ready to send (`§4.3`).
// - **The state column is drawn only where there is a state.** A machine that is running (or has run)
//   carries `pending` / `mapped` / `failed: …` per mapping; a machine that does not exist yet has no
//   listeners to report, so the column is left out rather than filled with guesses.
// - **`disabled`** is a running machine: the listeners are bound when QEMU starts, so the editor offers
//   nothing that could only fail (`§4.3`).

import { useEffect, useMemo, useState } from 'react';

// The editor's styles travel with it: it is used by two dialogs (the create form and the settings
// dialog), so the component that renders the table is the one that brings its rules.
import './VmPortsField.css';

/// The bind address a new mapping starts on (`§4.3`): `127.0.0.1`, so a guest port stays on this host
/// until the operator writes an address that says otherwise.
const LOOPBACK = '127.0.0.1';

/// `127.0.0.1:2222` as its two halves. A bare port has no address of its own, which is what loopback
/// means in the list spelling; an IPv6 literal keeps its brackets (`[::1]:2222`).
export function splitHost(host) {
  const text = String(host ?? '').trim();
  const at = text.lastIndexOf(':');
  if (at === -1) return { address: '', port: text };
  return { address: text.slice(0, at), port: text.slice(at + 1) };
}

/// One row as the **list spelling** the API takes (`§4.3`): `[address:]port:guestport[/proto]`, where the
/// last colon is the guest's port. Loopback is written as the bare port and `tcp` is left off, so the
/// table sends exactly the short forms the API documents — `2222:22`, `0.0.0.0:8080:80`, `5353:53/udp`.
export function portSpec(row) {
  const host = row.address && row.address !== LOOPBACK ? `${row.address}:${row.host}` : row.host;
  return `${host}:${row.guest}${row.proto === 'udp' ? '/udp' : ''}`;
}

/// One mapping of a machine's **status** (`{ host, to, proto, state }`) as a table row.
function rowOfPort(port, index) {
  const { address, port: host } = splitHost(port?.host);
  return {
    key: `port-${index}-${port?.host ?? ''}-${port?.to ?? ''}-${port?.proto ?? ''}`,
    address,
    host,
    guest: String(port?.to ?? ''),
    proto: String(port?.proto ?? 'tcp'),
    state: String(port?.state ?? ''),
  };
}

/// The same row, from the **definition's** spelling (`"2222:22"`): a caller's list may be the list the
/// API takes rather than the objects the status carries, and the table shows either.
function rowOfSpec(spec, index) {
  const text = String(spec ?? '').trim();
  const slash = text.lastIndexOf('/');
  const proto = slash === -1 ? 'tcp' : text.slice(slash + 1) || 'tcp';
  const head = slash === -1 ? text : text.slice(0, slash);
  const at = head.lastIndexOf(':');
  const { address, port: host } = splitHost(at === -1 ? '' : head.slice(0, at));
  return {
    key: `spec-${index}-${text}`,
    address,
    host: at === -1 ? head : host,
    guest: at === -1 ? '' : head.slice(at + 1),
    proto,
    state: '',
  };
}

/// The same row again. A caller may hold rows in **this** shape and hand them back — the settings dialog
/// does, because it is the one that keeps the `state` the manager reported for each mapping — so the
/// normalizer is idempotent: a row it produced is still a row, and its state survives the round trip.
function rowOfRow(row, index) {
  return {
    key: `row-${index}-${row.address ?? ''}-${row.host ?? ''}-${row.guest ?? ''}/${row.proto ?? 'tcp'}`,
    address: String(row.address ?? ''),
    host: String(row.host ?? ''),
    guest: String(row.guest ?? ''),
    proto: String(row.proto ?? 'tcp'),
    state: String(row.state ?? ''),
  };
}

/// Every mapping of a list as table rows: the status's objects (`{ host, to, proto, state }`), the
/// definition's spelling (`"2222:22"`), or rows this component already produced.
export function portRows(ports) {
  return (Array.isArray(ports) ? ports : []).map((entry, index) => {
    if (typeof entry === 'string') return rowOfSpec(entry, index);
    if (entry && typeof entry === 'object' && 'guest' in entry) return rowOfRow(entry, index);
    return rowOfPort(entry, index);
  });
}

/// A row's host side as the table reads it. A row written as the bare port **is** loopback (`§4.3`), so
/// it reads as `127.0.0.1:2222` — the same address the manager reports for it, and the one an operator
/// needs to see to know it is not on the network.
function hostLabel(row) {
  return `${row.address || LOOPBACK}:${row.host}`;
}

export default function VmPortsField({ ports, onChange, disabled = false }) {
  const rows = useMemo(() => portRows(ports), [ports]);
  // The row the small modal is writing, and whether it is a new one (`index` −1) or an edit.
  const [draft, setDraft] = useState(null);
  const [draftError, setDraftError] = useState('');
  // The state column is drawn when any row carries one. A caller with no machine to ask (the create
  // form) gets a table of four columns instead of a column of empty cells.
  const showsState = rows.some((row) => row.state !== '');

  // Escape closes **this** modal, and nothing else: the dialog this editor sits in must not close
  // underneath it. The listener is on the capture phase so the key is seen before the dialog's own.
  useEffect(() => {
    if (!draft) return undefined;
    const onKey = (event) => {
      if (event.key !== 'Escape') return;
      event.stopPropagation();
      setDraft(null);
      setDraftError('');
    };
    window.addEventListener('keydown', onKey, true);
    return () => window.removeEventListener('keydown', onKey, true);
  }, [draft]);

  const openAdd = () => {
    setDraftError('');
    setDraft({ index: -1, address: LOOPBACK, host: '', guest: '', proto: 'tcp', state: '' });
  };

  const openEdit = (index) => {
    const row = rows[index];
    if (!row) return;
    setDraftError('');
    setDraft({
      index,
      address: row.address || LOOPBACK,
      host: row.host,
      guest: row.guest,
      proto: row.proto || 'tcp',
      state: row.state,
    });
  };

  /// Hand the caller the whole list, in the spelling the API takes: an edit stays where it was, an add
  /// goes to the end. Nothing else goes back — the `state` a row is shown with belongs to the caller
  /// (only it knows what the manager last reported), and only the mappings travel.
  const keepMapping = () => {
    const host = draft.host.trim();
    const guest = draft.guest.trim();
    if (host === '' || guest === '') {
      setDraftError('A mapping needs a host port and a guest port.');
      return;
    }
    const specs = rows.map(portSpec);
    const spec = portSpec({ address: draft.address.trim(), host, guest, proto: draft.proto });
    const next = draft.index === -1 ? [...specs, spec] : specs.map((entry, at) => (at === draft.index ? spec : entry));
    setDraft(null);
    setDraftError('');
    onChange?.(next);
  };

  const removeMapping = (index) => {
    onChange?.(rows.map(portSpec).filter((_, at) => at !== index));
  };

  return (
    <section className="vm-ports" aria-label="Ports">
      {/* What the section is, in one line on its heading; what each column means is each column
          header's own tooltip, and the mapping's four facts are the small modal's fields (`§4.3`).
          The operator asked for explanations to be hints, not paragraphs holding the table open. */}
      <h3
        className="vm-ports__title"
        title="The only way anything reaches a guest from this host: the harness binds each mapping and carries the traffic in; served while the machine runs."
      >
        Ports
      </h3>
      <table className="vm-ports__table" aria-label="Ports">
        <thead>
          <tr>
            <th scope="col" title="The address and port this host binds; a bare port binds 127.0.0.1.">Host</th>
            <th scope="col" title="The port the guest's own service listens on.">Guest</th>
            <th scope="col" title="The transport the traffic is carried over.">Protocol</th>
            {showsState ? (
              <th scope="col" title="What the manager reports for the mapping; pending until the machine runs.">
                State
              </th>
            ) : null}
            <th scope="col">Actions</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((row, index) => (
            <tr key={row.key}>
              <td className="vm-ports__host">{hostLabel(row)}</td>
              <td>{row.guest}</td>
              <td>{row.proto}</td>
              {/* A row the manager has not reported yet is `pending`: that is what it will be. */}
              {showsState ? <td className="vm-ports__state">{row.state || 'pending'}</td> : null}
              <td className="vm-ports__actions">
                <button
                  type="button"
                  aria-label={`Edit ${hostLabel(row)}:${row.guest}/${row.proto}`}
                  disabled={disabled}
                  onClick={() => openEdit(index)}
                >
                  Edit
                </button>
                <button
                  type="button"
                  aria-label={`Delete ${hostLabel(row)}:${row.guest}/${row.proto}`}
                  disabled={disabled}
                  onClick={() => removeMapping(index)}
                >
                  Delete
                </button>
              </td>
            </tr>
          ))}
          {rows.length === 0 ? (
            <tr>
              <td colSpan={showsState ? 5 : 4}>No mapped ports: the guest is not reachable from this host.</td>
            </tr>
          ) : null}
        </tbody>
      </table>
      <button
        type="button"
        className="vm__create"
        aria-label="Add a port mapping"
        title="Add a mapping: a host port (or address:port) carried to the guest's port."
        disabled={disabled}
        onClick={openAdd}
      >
        Add port
      </button>

      {/* The small modal the spec asks for: one mapping's four facts, and nothing else. It is a dialog of
          its own so Escape closes it without closing the dialog under it. */}
      {draft ? (
        <div className="modal-overlay vm-ports__overlay" role="dialog" aria-modal="true" aria-label="Port mapping">
          <div className="modal modal--vm-ports">
            <header className="modal__header">
              <h3 className="modal__title">{draft.index === -1 ? 'Add a port mapping' : 'Edit the port mapping'}</h3>
              <button
                type="button"
                className="modal__close"
                aria-label="Close the port mapping"
                onClick={() => setDraft(null)}
              >
                ×
              </button>
            </header>
            <div className="modal__body vm-ports__body">
              <label className="vm__field">
                <span>Bind address</span>
                <input
                  aria-label="Bind address"
                  type="text"
                  title="The host address the mapping listens on: 127.0.0.1 keeps it on this host, 0.0.0.0 publishes it."
                  value={draft.address}
                  disabled={disabled}
                  onChange={(event) => setDraft({ ...draft, address: event.target.value })}
                />
              </label>
              <div className="vm-ports__row">
                <label className="vm__field">
                  <span>Host port</span>
                  <input
                    aria-label="Host port"
                    type="number"
                    min="1"
                    max="65535"
                    title="The port on this host that reaches the guest's port."
                    value={draft.host}
                    disabled={disabled}
                    onChange={(event) => setDraft({ ...draft, host: event.target.value })}
                  />
                </label>
                <label className="vm__field">
                  <span>Guest port</span>
                  <input
                    aria-label="Guest port"
                    type="number"
                    min="1"
                    max="65535"
                    title="The port the guest's own service listens on."
                    value={draft.guest}
                    disabled={disabled}
                    onChange={(event) => setDraft({ ...draft, guest: event.target.value })}
                  />
                </label>
                <label className="vm__field">
                  <span>Protocol</span>
                  <select
                    aria-label="Protocol"
                    title="The transport the traffic is carried over."
                    value={draft.proto}
                    disabled={disabled}
                    onChange={(event) => setDraft({ ...draft, proto: event.target.value })}
                  >
                    <option value="tcp">TCP</option>
                    <option value="udp">UDP</option>
                  </select>
                </label>
              </div>
              {draftError ? <p className="modal__error" role="alert">{draftError}</p> : null}
            </div>
            <footer className="modal__footer">
              <button type="button" className="modal__cancel" onClick={() => setDraft(null)}>Cancel</button>
              <button type="button" className="vm__create" onClick={keepMapping} disabled={disabled}>
                Save mapping
              </button>
            </footer>
          </div>
        </div>
      ) : null}
    </section>
  );
}
