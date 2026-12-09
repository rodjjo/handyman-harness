// The VM media library's **form**: the upload of a new library item, or the editor for one that is
// already there (`specs/qemu-vms-specs.md` §1.5 and §2.4, `specs/virtual-machine-front-end.md`).
//
// **The list is not here.** Every image — in its three sections by kind — and the toolbar that adds,
// edits and removes one is the Virtual machines tab's (`VmPanel.jsx`): a second list in this dialog
// would be a second place to keep honest about what the library holds, and a dialog opened *for one
// image* has no business deleting another. `editImageId` says which item to edit and its form patches
// that item's **metadata** through `PATCH /api/vm-images/{id}`; no id at all is the **upload** form.
//
// **Three doors into the library**, and the operator asked for all of them: **upload** a file this
// browser has, **download** one from an `http(s)` address (the *server* fetches it — the operator's
// machine never sees the bytes), and **import** a file already at a path on the machine the harness
// runs on. The last one was removed once, on the instruction *"we do not need 'Add from a path on the
// host'"*; the operator has since asked for it back by name, and the API (`POST /api/vm-images`) has
// carried it all along — this dialog is simply its door again. Everything the three share (kind,
// name, architecture, machine type, format) is one set of fields, so switching door keeps what has
// been typed.
//
// **The agent has none of these doors.** The media library and the recipe book are the operator's:
// `VM_TOOL_NAMES` holds machine tools only, and the API routes below are the dialogs' (`§1.5`).
//
// The two modes differ in exactly one thing (`specs/virtual-machine-front-end.md`: *"the difference is
// edit does not show uploading related components"*): the edit form has no source picker and no
// progress bar, because the bytes are never in play. Everything else is editable — **including the
// kind**: an upload can pick the wrong one (a raw `.img` is valid media as a base disk *and* as an
// installer, and a firmware item's format is never checked at all, so the library accepted it without
// complaint), and the operator is who knows which one it is. Correcting a name costs nothing and
// replaces nothing (§1.5).
//
// Upload is a raw `POST` — the file's bytes are the body, no multipart and no base64 — so the progress
// bar is the only reason this file uses `XMLHttpRequest`: `upload.onprogress` is what `fetch` cannot
// report. The download's progress is the *answer's* stream instead (`application/x-ndjson`), which is
// why it goes through `client.downloadVmImage`; the import is one JSON request with no bytes in it.
//
// The two exits are deliberate. **Cancel** puts the form back to what it opened with (the item's own
// values, or an empty add) and the **×** (or Escape) closes the dialog; a **save**, an **upload**, a
// **download** or an **import** stays open, says so, and leaves the list to the panel through
// `onChanged` (`VmEditModal`'s rule).

import { useEffect, useState } from 'react';
import VmMachineField from './VmMachineField.jsx';
import { formatBytes } from './vm.js';

/// The three sections, in the order a person meets them: a base disk is cloned, an installer is
/// booted once, firmware is what the machine boots into. The upload form's kind picker reads it.
const SECTIONS = [
  { kind: 'base', label: 'Base disks' },
  { kind: 'installer', label: 'Installers' },
  { kind: 'firmware', label: 'Firmware' },
];

/// The three doors into the library, in the order they help: the file is here, the file is at an
/// address, the file is already on this machine. Each names its own source field and its own verb.
const SOURCES = [
  {
    id: 'upload',
    label: 'Upload a file',
    hint: 'the bytes come from this browser',
    field: 'Image file',
    verb: 'Upload',
    busyVerb: 'Uploading…',
  },
  {
    id: 'url',
    label: 'Download from a URL',
    hint: 'the harness fetches an http(s) address and puts it in the library',
    field: 'Image URL',
    verb: 'Download',
    busyVerb: 'Downloading…',
  },
  {
    id: 'host',
    label: 'Import from a path',
    hint: 'the file is already on the machine that runs the harness',
    field: 'Host path',
    verb: 'Import',
    busyVerb: 'Importing…',
  },
];

/// The last path segment of an address or a path, without its extension: the name a door suggests
/// when the operator typed none. A URL's own query and fragment are not part of a file name.
function suggestedName(raw) {
  const path = String(raw ?? '').split(/[?#]/)[0];
  const last = path.split('/').filter(Boolean).pop() ?? '';
  return decodeURIComponent(last).replace(/\.[^.]+$/, '');
}

/// A byte count as the transferred line reads it: `formatBytes` renders zero as an em dash (there is
/// no size to speak of), but a download that has not moved yet is genuinely *zero bytes*, not unknown.
function showBytes(bytes) {
  return Number(bytes) > 0 ? formatBytes(bytes) : '0 B';
}

/// A checksum as a person compares it: the head, with the length still obvious from the ellipsis.
///
/// It stays exported for the panel's rows, which show the same short form rather than growing a second
/// rule for how much of a hash is enough to tell two uploads apart.
export function shortSha(sha) {
  if (!sha) return '—';
  return sha.length > 12 ? `${sha.slice(0, 12)}…` : sha;
}

/// Correct a library item's facts (`PATCH /api/vm-images/{id}`, §1.5): the fields `MediaChanges`
/// carries — the **kind** among them, because an upload can get it wrong — and never the file itself.
///
/// `client.updateVmImage` is the door this goes through. A build whose client does not have the method
/// yet still gets a working *Edit* from the same-origin `PATCH` below, which is one line of JSON; the
/// upload needs `XMLHttpRequest` only because a progress bar needs `upload.onprogress`, and nothing
/// here has a progress bar.
async function patchImage(client, sessionId, imageId, changes) {
  try {
    if (typeof client?.updateVmImage === 'function') {
      return await client.updateVmImage(sessionId, imageId, changes);
    }
    const response = await fetch(`/api/vm-images/${encodeURIComponent(imageId)}`, {
      method: 'PATCH',
      credentials: 'same-origin',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ session_id: sessionId, ...changes }),
    });
    const body = await response.json().catch(() => null);
    return body ?? { status: 'error', error: `the image could not be saved (HTTP ${response.status})` };
  } catch (err) {
    return { status: 'error', error: String(err?.message ?? err) };
  }
}

/// The metadata form's blank state: an add form has no item to fill from.
const EMPTY_DRAFT = { kind: 'base', name: '', arch: '', machine: '', format: '', virtualSize: '', notes: '' };

/// What a *new* item's fields hold before anything is typed. The three doors share one draft — the
/// name, kind and architecture do not change because the bytes come from somewhere else — and it
/// starts at `installer`, which is what an operator adds most often.
const EMPTY_NEW = { kind: 'installer', name: '', arch: '', machine: '', format: '' };

export default function VmImagesModal({ client, sessionId = '', onClose, onChanged, editImageId = '' }) {
  // The library, because the edit form is filled from the item the caller named (`editImageId` is an
  // id, not a copy of the item — the library is the truth about what it holds right now).
  const [images, setImages] = useState(() => client?.getVmImages?.(sessionId)?.images ?? []);
  // The architectures this host's QEMU can run (`GET /api/vm-architectures`): the picker every door
  // shares, so an operator never types an architecture and cannot mistype one into a spec.
  const [architectures, setArchitectures] = useState([]);
  const [draft, setDraft] = useState(EMPTY_DRAFT);
  // Which item the draft was filled for, so a later library refresh cannot overwrite what is being
  // typed, while an id the library has not answered for yet still fills the form when it arrives.
  const [filledId, setFilledId] = useState('');
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [busy, setBusy] = useState(false);
  // Which of the three doors is open, the fields they share, and each door's own source field.
  const [source, setSource] = useState('upload');
  const [newDraft, setNewDraft] = useState(EMPTY_NEW);
  const [file, setFile] = useState(null);
  const [url, setUrl] = useState('');
  const [hostPath, setHostPath] = useState('');
  // The upload's own fraction (XHR reports it) and the download's byte counts (the server streams
  // them). Only the door that is running has one; the other is null and draws no bar.
  const [progress, setProgress] = useState(null);
  const [transferred, setTransferred] = useState(null);
  const [adding, setAdding] = useState('');
  const [fileInputKey, setFileInputKey] = useState(0);

  // The item being edited, when the caller named one.
  const editing = editImageId ? images.find((image) => image.id === editImageId) ?? null : null;

  const refresh = async () => {
    const [body, archs] = await Promise.all([
      client?.loadVmImages?.(sessionId)?.catch?.(() => null) ?? Promise.resolve(null),
      client?.loadVmArchitectures?.(sessionId)?.catch?.(() => null) ?? Promise.resolve(null),
    ]);
    if (Array.isArray(body?.images)) setImages(body.images);
    if (Array.isArray(archs?.architectures)) setArchitectures(archs.architectures);
    return body;
  };

  // Read the library and the architectures once, when the dialog opens.
  useEffect(() => {
    refresh();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [client, sessionId]);

  // Fill the metadata form from the item the caller named, once the library answers for it.
  useEffect(() => {
    if (!editImageId || filledId === editImageId) return;
    const image = images.find((entry) => entry.id === editImageId);
    if (!image) return;
    setFilledId(editImageId);
    setDraft({
      kind: image.kind ?? 'base',
      name: image.name ?? '',
      arch: image.arch ?? '',
      machine: image.machine ?? '',
      format: image.format ?? '',
      virtualSize: image.virtual_size == null ? '' : String(image.virtual_size),
      notes: image.notes ?? '',
    });
  }, [editImageId, images, filledId]);

  // Escape closes, like every other modal here.
  useEffect(() => {
    const onKey = (event) => {
      if (event.key !== 'Escape') return;
      onClose?.();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);

  /// Add one item through whichever door is open (`§1.5`). The three share the draft's metadata and
  /// differ only in where the bytes come from — a file in this browser, an `http(s)` address the
  /// harness fetches, or a path already on the harness's own machine — so the checks, the clearing and
  /// the notice are per door, and everything else is one path.
  const startAdd = async (event) => {
    event.preventDefault();
    const kind = newDraft.kind;
    const name = newDraft.name.trim();
    const shared = {
      kind,
      arch: newDraft.arch || undefined,
      machine: newDraft.machine.trim() || undefined,
      format: newDraft.format.trim().toLowerCase() || undefined,
    };
    setError('');
    setNotice('');
    setProgress(null);
    setTransferred(null);

    if (source === 'upload') {
      if (!file) {
        setError('Choose a file to upload.');
        return;
      }
      setAdding('upload');
      const result = await client.uploadVmImage({
        ...shared,
        sessionId,
        file,
        name: name || file.name,
        onProgress: (value) => setProgress(value),
      });
      setAdding('');
      if (result?.status === 'error') {
        setError(result.error || 'the upload failed');
        return;
      }
      setProgress(1);
      setFile(null);
      setFileInputKey((value) => value + 1);
      setNotice(`Uploaded${result?.image?.name ? ` ${result.image.name}` : ''}.`);
      await refresh();
      onChanged?.();
      return;
    }

    if (source === 'url') {
      const address = url.trim();
      if (address === '') {
        setError('The image needs an http(s) address to download from.');
        return;
      }
      setAdding('url');
      const result = await client.downloadVmImage({
        ...shared,
        sessionId,
        url: address,
        name: name || suggestedName(address),
        onProgress: ({ received, total }) => setTransferred({ received, total }),
      });
      setAdding('');
      if (result?.status === 'error') {
        setError(result.error || 'the download failed');
        return;
      }
      setTransferred(null);
      setUrl('');
      setNotice(`Downloaded${result?.image?.name ? ` ${result.image.name}` : ''} to the library.`);
      await refresh();
      onChanged?.();
      return;
    }

    // The file is already on this machine: `POST /api/vm-images` copies it in and hashes it. The copy
    // is local, so this door has no bar — only the wait.
    const path = hostPath.trim();
    if (path === '') {
      setError('The image needs the path of a file on this machine.');
      return;
    }
    setAdding('host');
    const result = await (client?.addVmImage?.(sessionId, {
      ...shared,
      name: name || suggestedName(path),
      path,
    })?.catch?.(() => null) ?? Promise.resolve(null));
    setAdding('');
    if (result && result.status === 'error') {
      setError(result.error || 'the image could not be imported');
      return;
    }
    setHostPath('');
    setNotice(`Imported${result?.image?.name ? ` ${result.image.name}` : ''} into the library.`);
    await refresh();
    onChanged?.();
  };

  /// Save the item's facts (`PATCH /api/vm-images/{id}`): the name and the note as the form has them,
  /// the **kind** — the correction this form exists for — and the fields the backend validates **by
  /// kind** only when they are set (`MediaChanges` is `Option` per field, which means "the operator
  /// corrected this", so it cannot express "clear the architecture", and an empty one would be refused
  /// by name instead of cleared).
  const saveDetails = async (event) => {
    event.preventDefault();
    if (!editImageId) return;
    if (draft.name.trim() === '') {
      setError('The image needs a name.');
      return;
    }
    setBusy(true);
    setError('');
    setNotice('');
    const changes = { name: draft.name.trim(), notes: draft.notes, kind: draft.kind };
    if (draft.arch) changes.arch = draft.arch;
    if (draft.machine.trim()) changes.machine = draft.machine.trim();
    if (draft.format.trim()) changes.format = draft.format.trim().toLowerCase();
    // Only a base disk has a size: switching the kind away from `base` clears it here (see
    // `chooseKind`), so nothing stale is sent, and the backend drops one the new kind cannot carry.
    if (draft.kind === 'base' && draft.virtualSize.trim()) changes.virtual_size = draft.virtualSize.trim();
    const result = await patchImage(client, sessionId, editImageId, changes);
    setBusy(false);
    if (!result || result.status === 'error') {
      setError(result?.error || 'the image could not be saved');
      return;
    }
    setNotice(`Saved${result?.image?.name ? ` ${result.image.name}` : ''}.`);
    await refresh();
    onChanged?.();
  };

  /// Throw away what has been typed: back to the item's own values (or nothing, for an upload form).
  const discard = () => {
    setDraft(
      editing
        ? {
            kind: editing.kind ?? 'base',
            name: editing.name ?? '',
            arch: editing.arch ?? '',
            machine: editing.machine ?? '',
            format: editing.format ?? '',
            virtualSize: editing.virtual_size == null ? '' : String(editing.virtual_size),
            notes: editing.notes ?? '',
          }
        : EMPTY_DRAFT,
    );
    setError('');
    setNotice('');
  };

  /// The upload form's architecture picker: every architecture we know, with what this host's
  /// `qemu-system-*` can actually run selectable and the rest shown *as missing* (with the binary's
  /// name). A value that is already set stays selectable, so opening the form never silently drops a
  /// declared architecture.
  /// The board the platform takes when the image names none (`virt` for aarch64, `q35` for x86_64):
  /// the machine picker's empty option says it.
  const defaultMachineFor = (arch) => architectures.find((row) => row.arch === arch)?.machine ?? '';

  const archSelector = (value, onChange, label) => {
    const runnable = architectures.filter((row) => row.present);
    // What this host can run is the picker's tooltip rather than a line under it: the options already
    // say *not installed* for the rest, and the form's space is for fields.
    const runnableTitle = architectures.length
      ? `Runnable here: ${runnable.length ? runnable.map((row) => row.arch).join(', ') : 'nothing — install QEMU'}`
      : '';
    return (
      <label className="vm-images__field">
        <span>Architecture</span>
        <select
          aria-label={label}
          title={runnableTitle || undefined}
          value={value}
          onChange={(event) => onChange(event.target.value)}
        >
          <option value="">no architecture</option>
          {architectures.map((row) => (
            <option key={row.arch} value={row.arch} disabled={!row.present && row.arch !== value}>
              {row.present ? row.arch : `${row.arch} — not installed (${row.binary})`}
            </option>
          ))}
        </select>
      </label>
    );
  };

  /// Change the kind the **edit** form holds. A size belongs to a base disk (`§1.5`): switching to
  /// installer or firmware clears the field as it goes, so what the form shows is what will be sent —
  /// the backend drops one the new kind cannot carry, because `MediaChanges` cannot express "clear this".
  const chooseKind = (kind) => {
    setDraft((previous) => ({ ...previous, kind, virtualSize: kind === 'base' ? previous.virtualSize : '' }));
  };

  /// Change the kind a **new** item will be. The add form carries no size (the edit form sets one
  /// afterwards), so this is the kind alone.
  const chooseNewKind = (kind) => setNewDraft((previous) => ({ ...previous, kind }));

  const kindSelector = (value, onChange, label) => (
    <label className="vm-images__field">
      <span>{label}</span>
      <select aria-label={label} value={value} onChange={(event) => onChange(event.target.value)}>
        {SECTIONS.map((section) => (
          <option key={section.kind} value={section.kind}>{section.label}</option>
        ))}
      </select>
    </label>
  );

  return (
    <div className="modal-overlay modal-overlay--vm-images" role="dialog" aria-modal="true" aria-label="VM images">
      <div className="vm-images__scrim" onClick={onClose} aria-hidden="true" />
      <div className="modal modal--vm-images">
        <header className="modal__header">
          <h2 className="modal__title">VM images</h2>
          <button type="button" className="modal__close" onClick={onClose} aria-label="Close VM images">×</button>
        </header>

        <div className="modal__body vm-images__body">
          {editImageId ? (
            /* *Edit*: the item's own facts, never its file. The **kind** is one of them: an upload can
               get it wrong and the operator is who knows which one it is (§1.5). Replacing the bytes
               stays the upload form's job. */
            <form className="vm-images__form vm-images__form--details" onSubmit={saveDetails} aria-label="Edit image">
              {kindSelector(draft.kind, chooseKind, 'Image kind')}
              <label className="vm-images__field">
                <span>Name</span>
                <input
                  aria-label="Image name"
                  value={draft.name}
                  onChange={(event) => setDraft({ ...draft, name: event.target.value })}
                />
              </label>
              {archSelector(
                draft.arch,
                // The board goes with the architecture: a `raspi3b` left on an x86_64 image is a machine
                // QEMU has no board for, and the picker's list has already changed under it.
                (value) => setDraft({ ...draft, arch: value, machine: '' }),
                'Image architecture',
              )}
              <VmMachineField
                client={client}
                sessionId={sessionId}
                arch={draft.arch}
                value={draft.machine}
                onChange={(machine) => setDraft({ ...draft, machine })}
                label="Image machine type"
                fieldClass="vm-images__field"
                defaultMachine={defaultMachineFor(draft.arch)}
              />
              <label className="vm-images__field">
                <span>Format</span>
                <input
                  aria-label="Image format"
                  value={draft.format}
                  onChange={(event) => setDraft({ ...draft, format: event.target.value })}
                />
              </label>
              {/* A size is a disk's property: an installer is optical media and a firmware item is what
                  a machine boots into, so neither offers the field at all. */}
              {draft.kind === 'base' ? (
                <label className="vm-images__field">
                  <span>Virtual size</span>
                  <input
                    aria-label="Image virtual size"
                    value={draft.virtualSize}
                    onChange={(event) => setDraft({ ...draft, virtualSize: event.target.value })}
                  />
                </label>
              ) : null}
              {/* Notes are prose about the whole image, not one of the pairs of facts: the field
                  takes the row in the form's grid. */}
              <label className="vm-images__field vm-images__field--wide">
                <span>Notes</span>
                <input
                  aria-label="Image notes"
                  value={draft.notes}
                  onChange={(event) => setDraft({ ...draft, notes: event.target.value })}
                />
              </label>
              <div className="vm-images__actions">
                <button type="button" className="vm-images__cancel" onClick={discard} disabled={busy}>
                  Cancel
                </button>
                <button type="submit" className="vm-images__submit" disabled={busy}>
                  {busy ? 'Saving…' : 'Save details'}
                </button>
              </div>
            </form>
          ) : (
            <section className="vm-images__add" aria-label="Add an image">
              {/* Which door. The three share every field below, so switching keeps what was typed and
                  only the source line changes — the operator can start typing a name, remember the
                  file is already on the machine, and not lose it. */}
              <div className="vm-images__sources" role="group" aria-label="Where the image comes from">
                {SOURCES.map((entry) => (
                  <button
                    key={entry.id}
                    type="button"
                    className={`vm-images__source${source === entry.id ? ' vm-images__source--on' : ''}`}
                    aria-pressed={source === entry.id}
                    title={entry.hint}
                    onClick={() => {
                      setSource(entry.id);
                      setError('');
                      setNotice('');
                    }}
                  >
                    {entry.label}
                  </button>
                ))}
              </div>
              <form className="vm-images__form" onSubmit={startAdd} aria-label="Add an image">
                {kindSelector(newDraft.kind, chooseNewKind, 'New image kind')}
                <label className="vm-images__field">
                  <span>Name</span>
                  <input
                    aria-label="New image name"
                    value={newDraft.name}
                    placeholder={source === 'upload' ? undefined : suggestedName(source === 'url' ? url : hostPath) || undefined}
                    onChange={(event) => setNewDraft({ ...newDraft, name: event.target.value })}
                  />
                </label>
                {archSelector(
                  newDraft.arch,
                  // The board goes with the architecture, here as in the edit form: a `raspi3b` left on
                  // an x86_64 image is a machine QEMU has no board for.
                  (value) => setNewDraft({ ...newDraft, arch: value, machine: '' }),
                  'New image architecture',
                )}
                <VmMachineField
                  client={client}
                  sessionId={sessionId}
                  arch={newDraft.arch}
                  value={newDraft.machine}
                  onChange={(machine) => setNewDraft({ ...newDraft, machine })}
                  label="New image machine type"
                  fieldClass="vm-images__field"
                  defaultMachine={defaultMachineFor(newDraft.arch)}
                />
                {/* The format is a **hint for the file's name** (`media.<ext>`): the library detects the
                    real one from the bytes and says so in the log when they disagree. */}
                <label className="vm-images__field">
                  <span>Format</span>
                  <input
                    aria-label="New image format"
                    value={newDraft.format}
                    onChange={(event) => setNewDraft({ ...newDraft, format: event.target.value })}
                  />
                </label>

                {/* The one field that makes the doors different. */}
                {source === 'upload' ? (
                  <label className="vm-images__field vm-images__field--file">
                    <span>File</span>
                    <input
                      key={fileInputKey}
                      aria-label="Image file"
                      type="file"
                      onChange={(event) => {
                        const chosen = event.target.files?.[0] ?? null;
                        setFile(chosen);
                        if (chosen && newDraft.name.trim() === '') {
                          setNewDraft((previous) => ({ ...previous, name: chosen.name.replace(/\.[^.]+$/, '') }));
                        }
                      }}
                    />
                  </label>
                ) : null}
                {source === 'url' ? (
                  <label className="vm-images__field vm-images__field--wide">
                    <span>URL</span>
                    <input
                      aria-label="Image URL"
                      placeholder="https://cloud-images.ubuntu.com/noble/current/noble-server-cloudimg-amd64.img"
                      value={url}
                      onChange={(event) => setUrl(event.target.value)}
                    />
                  </label>
                ) : null}
                {source === 'host' ? (
                  <label className="vm-images__field vm-images__field--wide">
                    <span>Path</span>
                    <input
                      aria-label="Host path"
                      placeholder="/var/lib/vm-images/debian.iso"
                      value={hostPath}
                      onChange={(event) => setHostPath(event.target.value)}
                    />
                  </label>
                ) : null}

                {/* Two bars, because the two transfers are measured differently. The upload's length is
                    known in this browser, so it is a fraction; the download's comes from the server's
                    stream, which knows the origin's length — or does not, and then the bar is
                    indeterminate rather than a lie. Importing copies on this machine and has no bar. */}
                {adding === 'upload' || (progress ?? 0) > 0 ? (
                  <progress className="vm-images__progress" aria-label="Upload progress" value={progress ?? 0} max={1} />
                ) : null}
                {adding === 'url' ? (
                  <>
                    <progress
                      className="vm-images__progress"
                      aria-label="Download progress"
                      {...(transferred?.total ? { value: transferred.received, max: transferred.total } : {})}
                    />
                    <p className="vm-images__transferred" role="status">
                      {transferred
                        ? transferred.total
                          ? `${showBytes(transferred.received)} of ${showBytes(transferred.total)}`
                          : `${showBytes(transferred.received)} downloaded`
                        : 'asking the address…'}
                    </p>
                  </>
                ) : null}

                <button
                  type="submit"
                  className="vm-images__submit"
                  disabled={adding !== ''}
                >
                  {adding ? SOURCES.find((entry) => entry.id === adding)?.busyVerb : SOURCES.find((entry) => entry.id === source)?.verb}
                </button>
              </form>
            </section>
          )}

          {notice ? <p className="vm-images__notice" role="status">{notice}</p> : null}
          {error ? <p className="modal__error" role="alert">{error}</p> : null}
        </div>
      </div>
    </div>
  );
}
