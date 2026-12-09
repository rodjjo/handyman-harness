// The recipe **form**: the editor for one recipe, or a blank one for a new recipe
// (`specs/qemu-vms-specs.md` §7.1, `specs/virtual-machine-front-end.md`).
//
// **The list is not here.** Every recipe, and the toolbar that adds, edits and removes one, is the
// Virtual machines tab's (`VmPanel.jsx`) — a second list in this dialog would be a second place to keep
// honest about what exists, and a dialog opened *for one recipe* has no business deleting another. So
// this is the form and nothing else: `editRecipeId` says which recipe to edit, and no id at all means a
// blank one (the panel's *New recipe*, and the machine dialog's *New recipe…*).
//
// The two exits are deliberate. **Cancel** discards what has been typed and puts the form back to what
// it opened with; the **×** (or Escape) closes the dialog and leaves the list to the panel. **Save**
// stays open and reports the backend's own sentence when it refuses (`VmEditModal`'s rule), and a
// recipe that has just been *created* becomes the one being edited — its id is known then, so pressing
// Save again updates it instead of asking the backend to create the same recipe twice.
//
// The architecture is picked from what this host's QEMU can actually run: `GET /api/vm-architectures`
// derives the list from the `qemu-system-*` binaries that exist, so a platform whose binary is
// missing is shown *as missing*, with the binary's name, instead of being offered and refused at
// start. An edit keeps such a platform if the recipe already names one (the shipped RISC-V recipe
// does), so opening a recipe cannot silently rewrite it to something this host happens to have.

import { useEffect, useState } from 'react';
import VmMachineField from './VmMachineField.jsx';

/// A blank form: the backend's own defaults, so "create" without touching a number makes the same
/// machine a recipe with no numbers would.
export const EMPTY_RECIPE = {
  name: '',
  arch: '',
  machine: '',
  memoryMb: '1024',
  cpus: '1',
  diskGb: '8',
  mediaKind: 'none',
  mediaId: '',
  summary: '',
  notes: '',
};

/// The form's fields from a recipe the API returned.
export function recipeToForm(recipe) {
  const mediaKind = recipe?.media?.installer ? 'installer' : recipe?.media?.base ? 'base' : 'none';
  return {
    name: recipe?.name ?? '',
    arch: recipe?.arch ?? '',
    machine: recipe?.machine ?? '',
    memoryMb: recipe?.memory_mb == null ? '' : String(recipe.memory_mb),
    cpus: recipe?.cpus == null ? '' : String(recipe.cpus),
    diskGb: recipe?.disk_gb == null ? '' : String(recipe.disk_gb),
    mediaKind,
    mediaId: mediaKind === 'installer' ? recipe.media.installer ?? '' : mediaKind === 'base' ? recipe.media.base ?? '' : '',
    summary: recipe?.summary ?? '',
    notes: recipe?.notes ?? '',
  };
}

/// The recipe the form describes, as the API takes it.
///
/// `media` is always present (empty means "a blank disk"), because an edit *replaces* the recipe:
/// leaving the key out would keep the old media instead of clearing it.
export function formToRecipe(form) {
  const recipe = { name: form.name.trim(), arch: form.arch, media: {} };
  if (form.machine.trim()) recipe.machine = form.machine.trim();
  if (form.memoryMb !== '') recipe.memory_mb = Number(form.memoryMb);
  if (form.cpus !== '') recipe.cpus = Number(form.cpus);
  if (form.diskGb !== '') recipe.disk_gb = Number(form.diskGb);
  if (form.mediaKind === 'installer' && form.mediaId) recipe.media = { installer: form.mediaId };
  if (form.mediaKind === 'base' && form.mediaId) recipe.media = { base: form.mediaId };
  if (form.summary.trim()) recipe.summary = form.summary.trim();
  if (form.notes.trim()) recipe.notes = form.notes.trim();
  return recipe;
}

/// The resources a recipe has, as a person reads them.
///
/// It stays exported because the panel's rows format the same string from here rather than growing a
/// second wording for "1024 MB · 1 CPU · 8 GB disk".
export function recipeResources(recipe) {
  const parts = [];
  if (recipe?.memory_mb != null) parts.push(`${recipe.memory_mb} MB`);
  if (recipe?.cpus != null) parts.push(`${recipe.cpus} CPU${recipe.cpus === 1 ? '' : 's'}`);
  if (recipe?.disk_gb != null) parts.push(`${recipe.disk_gb} GB disk`);
  return parts.join(' · ') || 'the harness defaults';
}

export default function VmRecipesModal({ client, sessionId = '', onClose, onChanged, editRecipeId = '' }) {
  const [architectures, setArchitectures] = useState([]);
  const [images, setImages] = useState(() => client?.getVmImages?.(sessionId)?.images ?? []);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [busy, setBusy] = useState(false);
  // What is being edited: `null` is a recipe that does not exist yet. The **whole** recipe is kept, so
  // the fields this form does not show (install steps, firmware, cpu) survive the save instead of
  // being flattened away.
  const [editing, setEditing] = useState(null);
  const [form, setForm] = useState(EMPTY_RECIPE);
  // What the dialog was opened with, so *Cancel* can put the form back to it — a discard, not a close.
  const [opened, setOpened] = useState({ editing: null, form: EMPTY_RECIPE });
  // Load the pickers (the library's media, the architectures this host can run) and open the form the
  // caller asked for. The recipe **book** is read too: the panel's list and this form share one client
  // cache, and the book is the fallback when the detail route cannot answer — an edit is never an
  // empty form because a second request failed.
  useEffect(() => {
    let cancelled = false;
    (async () => {
      const [book, archs, library] = await Promise.all([
        client?.loadVmRecipes?.(sessionId)?.catch?.(() => null) ?? Promise.resolve(null),
        client?.loadVmArchitectures?.(sessionId)?.catch?.(() => null) ?? Promise.resolve(null),
        client?.loadVmImages?.(sessionId)?.catch?.(() => null) ?? Promise.resolve(null),
      ]);
      if (cancelled) return;
      const archList = Array.isArray(archs?.architectures) ? archs.architectures : [];
      if (archList.length) setArchitectures(archList);
      if (Array.isArray(library?.images)) setImages(library.images);
      setError('');
      setNotice('');
      if (!editRecipeId) {
        // A new recipe starts on a platform that can actually run here.
        const first = archList.find((row) => row.present)?.arch ?? archList[0]?.arch ?? '';
        const blank = { ...EMPTY_RECIPE, arch: first };
        setEditing(null);
        setForm(blank);
        setOpened({ editing: null, form: blank });
        return;
      }
      const body = await (client?.getVmRecipe?.(sessionId, editRecipeId)?.catch?.(() => null) ?? Promise.resolve(null));
      if (cancelled) return;
      const whole = body?.recipe ?? (book?.recipes ?? []).find((entry) => entry.id === editRecipeId) ?? null;
      if (!whole) {
        setError(`the recipe '${editRecipeId}' is not in this harness`);
        return;
      }
      const filled = recipeToForm(whole);
      const current = { id: editRecipeId, recipe: whole };
      setEditing(current);
      setForm(filled);
      setOpened({ editing: current, form: filled });
    })();
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [client, sessionId, editRecipeId]);

  // Escape closes, like every other modal here. There is no nested modal in this dialog any more (the
  // delete confirmation belongs to the panel's list), so nothing else can own the key.
  useEffect(() => {
    const onKey = (event) => {
      if (event.key !== 'Escape') return;
      onClose?.();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);

  const present = architectures.filter((row) => row.present);
  const chosenArch = architectures.find((row) => row.arch === form.arch) ?? null;
  const mediaKindItems = form.mediaKind === 'none' ? [] : images.filter((image) => image.kind === form.mediaKind);
  // A recipe may name media the library does not have yet (§7.1): keep it selectable so an edit
  // does not silently drop it.
  const mediaInLibrary = mediaKindItems.some((image) => image.id === form.mediaId);

  /// Throw away what has been typed: back to the recipe this dialog opened with (or the blank form).
  const discard = () => {
    setForm(opened.form);
    setEditing(opened.editing);
    setError('');
    setNotice('');
  };

  const save = async (event) => {
    event.preventDefault();
    if (form.name.trim() === '') {
      setError('The recipe needs a name.');
      return;
    }
    if (form.arch === '') {
      setError('Pick an architecture.');
      return;
    }
    setBusy(true);
    setError('');
    setNotice('');
    const draft = { ...(editing?.recipe ?? {}), ...formToRecipe(form) };
    // Install steps only mean something with an installer: dropping the media drops them, rather
    // than saving a recipe the store would refuse as a contradiction.
    if (!draft.media?.installer && !draft.media?.base) delete draft.install;
    const result = editing?.id
      ? await (client?.updateVmRecipe?.(sessionId, editing.id, draft)?.catch?.(() => null) ?? Promise.resolve(null))
      : await (client?.createVmRecipe?.(sessionId, draft)?.catch?.(() => null) ?? Promise.resolve(null));
    setBusy(false);
    if (!result || result.status === 'error') {
      setError(result?.error || 'the recipe could not be saved');
      return;
    }
    // A created recipe is now the one being edited: its id is known, so the next Save updates it
    // instead of the store refusing a second recipe with the same name.
    const saved = result.recipe ?? null;
    if (saved?.id) {
      const current = { id: saved.id, recipe: saved };
      setEditing(current);
      setOpened({ editing: current, form: recipeToForm(saved) });
    }
    setNotice(saved?.name ? `Saved ${saved.name}.` : 'Saved.');
    onChanged?.();
  };

  return (
    <div className="modal-overlay modal-overlay--vm-recipes" role="dialog" aria-modal="true" aria-label="VM recipes">
      <div className="vm-recipes__scrim" onClick={onClose} aria-hidden="true" />
      <div className="modal modal--vm-recipes">
        <header className="modal__header">
          <h2 className="modal__title">VM recipes</h2>
          <button type="button" className="modal__close" onClick={onClose} aria-label="Close VM recipes">×</button>
        </header>

        <div className="modal__body vm-recipes__body">
          <form className="vm-recipes__form" onSubmit={save} aria-label={editing ? 'Edit recipe' : 'New recipe'}>
            <label className="vm-recipes__field">
              <span>Name</span>
              <input
                aria-label="Recipe name"
                value={form.name}
                onChange={(event) => setForm({ ...form, name: event.target.value })}
              />
            </label>

            <label className="vm-recipes__field">
              <span>Architecture</span>
              <select
                aria-label="Architecture"
                title={
                  present.length === 0
                    ? 'This host has no qemu-system-* binary: install QEMU (scripts/install-qemu.sh) and the list fills in.'
                    : `Runnable here: ${present.map((row) => row.arch).join(', ')}.`
                }
                value={form.arch}
                // The board goes with the architecture: the list under it changes, and a `q35` left on an
                // aarch64 recipe is a machine QEMU refuses at its first start. The empty value means the
                // new platform's own default.
                onChange={(event) => setForm({ ...form, arch: event.target.value, machine: '' })}
              >
                <option value="">Pick an architecture…</option>
                {architectures.map((row) => (
                  <option key={row.arch} value={row.arch} disabled={!row.present && row.arch !== form.arch}>
                    {row.present ? row.arch : `${row.arch} — not installed (${row.binary})`}
                  </option>
                ))}
              </select>
            </label>

            {/* The board is a **choice from this host's QEMU**, like the architecture above it — never
                typed (`VmMachineField`). */}
            <VmMachineField
              client={client}
              sessionId={sessionId}
              arch={form.arch}
              value={form.machine}
              onChange={(machine) => setForm({ ...form, machine })}
              label="Machine type"
              fieldClass="vm-recipes__field"
              defaultMachine={chosenArch?.machine ?? ''}
            />

            <label className="vm-recipes__field">
              <span>Memory (MB)</span>
              <input
                aria-label="Memory in MB"
                type="number"
                min="64"
                value={form.memoryMb}
                onChange={(event) => setForm({ ...form, memoryMb: event.target.value })}
              />
            </label>
            <label className="vm-recipes__field">
              <span>CPUs</span>
              <input
                aria-label="CPUs"
                type="number"
                min="1"
                value={form.cpus}
                onChange={(event) => setForm({ ...form, cpus: event.target.value })}
              />
            </label>
            <label className="vm-recipes__field">
              <span>Disk (GB)</span>
              <input
                aria-label="Disk size in GB"
                type="number"
                min="1"
                value={form.diskGb}
                onChange={(event) => setForm({ ...form, diskGb: event.target.value })}
              />
            </label>

            <label className="vm-recipes__field">
              <span>Media</span>
              <select
                aria-label="Media kind"
                title={
                  form.mediaKind === 'installer'
                    ? 'The machine boots this image first and installs onto an empty disk.'
                    : form.mediaKind === 'base'
                      ? 'The target disk is an overlay of this image: changes stay in the machine.'
                      : 'No media: the machine boots whatever firmware you give it against a blank disk.'
                }
                value={form.mediaKind}
                onChange={(event) => setForm({ ...form, mediaKind: event.target.value, mediaId: '' })}
              >
                <option value="none">a blank disk</option>
                <option value="installer">an installation image</option>
                <option value="base">a ready base disk</option>
              </select>
            </label>
            {form.mediaKind !== 'none' ? (
              <label className="vm-recipes__field">
                <span>{form.mediaKind === 'installer' ? 'Installer' : 'Base image'}</span>
                <select
                  aria-label={form.mediaKind === 'installer' ? 'Installer' : 'Base image'}
                  value={form.mediaId}
                  onChange={(event) => setForm({ ...form, mediaId: event.target.value })}
                >
                  <option value="">Pick from the library…</option>
                  {mediaKindItems.map((image) => (
                    <option key={image.id} value={image.id}>{image.name} ({image.arch ?? 'any'})</option>
                  ))}
                  {form.mediaId && !mediaInLibrary ? (
                    <option value={form.mediaId}>{form.mediaId} — not in the library yet</option>
                  ) : null}
                </select>
              </label>
            ) : null}

            {/* Summary and notes are prose about the whole recipe rather than one of its numbers:
                each takes the row in the form's grid. */}
            <label className="vm-recipes__field vm-recipes__field--wide">
              <span>Summary</span>
              <input
                aria-label="Recipe summary"
                value={form.summary}
                onChange={(event) => setForm({ ...form, summary: event.target.value })}
              />
            </label>
            <label className="vm-recipes__field vm-recipes__field--wide">
              <span>Notes</span>
              <input
                aria-label="Recipe notes"
                value={form.notes}
                onChange={(event) => setForm({ ...form, notes: event.target.value })}
              />
            </label>

            <div className="vm-recipes__actions">
              <button type="button" className="vm-recipes__cancel" onClick={discard} disabled={busy}>
                Cancel
              </button>
              <button type="submit" className="vm-recipes__save" disabled={busy}>
                {editing ? 'Save recipe' : 'Create recipe'}
              </button>
            </div>
          </form>

          {notice ? <p className="vm-recipes__notice" role="status">{notice}</p> : null}
          {error ? <p className="modal__error" role="alert">{error}</p> : null}
        </div>
      </div>
    </div>
  );
}
