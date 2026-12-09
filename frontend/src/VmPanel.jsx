// The **Virtual machines** tab of the right-hand notebook (`specs/virtual-machine-front-end.md` →
// *Notebook at the right*).
//
// It is a notebook inside the notebook: three sub-tabs — the workspace's **machines**, the **recipes**
// they are defined from and the **images** in the harness library — and, at the top of each, the
// actions that belong to whatever is selected. The actions are **icon buttons with hints**, not
// captions: a row of words above a list of names makes the list the smaller half of the panel.
//
// The machines' states are read the same way the manager read them: `GET /api/vms`, polled while the
// tab is mounted (a stopped machine that was started from the agent's side has to appear here without
// a reload) and refreshed from every action's own answer, which carries the machine it changed.
//
// Nothing in this panel is a second source of truth, and **no dialog repeats a list this panel already
// shows**: `VmModal` opens `solo` (one machine's display, or the create form), `VmInfoModal` and
// `VmEditModal` are one machine's details and its settings, and `VmRecipesModal`/`VmImagesModal` are
// the *forms* — new or edit — whose lists and add/edit/remove buttons are the three sub-tabs here.
// Each dialog is handed the item the operator chose (`focusVm`, `vm`, `editId`) and reports back
// through `client`; the panel only decides which one is open, and asks the backend again afterwards.

import { useCallback, useEffect, useRef, useState } from 'react';
import { useConfirmation } from './ConfirmDialog.jsx';
import VmImagesModal from './VmImagesModal.jsx';
import VmInfoModal from './VmInfoModal.jsx';
import VmEditModal from './VmEditModal.jsx';
import VmModal from './VmModal.jsx';
import VmRecipesModal from './VmRecipesModal.jsx';
import { formatBytes } from './vm.js';
import { useStore } from './hooks.js';

/// How often the machine list re-reads the backend while this tab is on screen. The same two seconds
/// the manager used: a state that changed elsewhere (the agent started a machine) is a fact here too.
const POLL_MS = 2000;

const SUB_TABS = [
  { id: 'vms', label: 'VM list' },
  { id: 'recipes', label: 'Recipe list' },
  { id: 'images', label: 'Image list' },
];

/// The icons, as path data for one 16×16 box. They are `stroke="currentColor"` and `fill="none"` so a
/// button's own colour (including its danger tint) paints them.
const ICONS = {
  create: 'M8 3.5v9M3.5 8h9',
  start: 'M5 3.5l7.5 4.5L5 12.5z',
  stop: 'M4.5 4.5h7v7h-7z',
  restart: 'M12.5 8a4.5 4.5 0 1 1-1.6-3.4M12.5 2.5v3h-3',
  screen: 'M2 3.5h12v7H2zM6 13h4M8 10.5V13',
  info: 'M8 7.2v4.3M8 4.6v.2',
  edit: 'M3 13l.8-2.8 6.4-6.4 2 2-6.4 6.4z',
  remove: 'M4 5.2h8M6.4 5.2V3.6h3.2v1.6M5.2 5.2l.6 7.2h4.4l.6-7.2',
};

function Icon({ name }) {
  return (
    <svg viewBox="0 0 16 16" width="15" height="15" aria-hidden="true" focusable="false">
      <path d={ICONS[name]} fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

/// One toolbar button: an icon, and its **hint** as both the tooltip and the accessible name — there
/// is no caption to read, so the name is what a screen reader and a test have to go on.
function Action({ icon, label, onClick, disabled = false, danger = false }) {
  return (
    <button
      type="button"
      className={`vmpanel__action${danger ? ' vmpanel__action--danger' : ''}`}
      aria-label={label}
      title={label}
      onClick={onClick}
      disabled={disabled}
    >
      <Icon name={icon} />
    </button>
  );
}

export default function VmPanel({ client: clientProp, sessionId = '' }) {
  const client = useStore(clientProp);
  const { confirm, dialog: confirmation } = useConfirmation();
  const [sub, setSub] = useState('vms');
  const [selectedVmId, setSelectedVmId] = useState('');
  const [selectedRecipeId, setSelectedRecipeId] = useState('');
  const [selectedImageId, setSelectedImageId] = useState('');
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  // Which dialog is up, and on what. One at a time: two dialogs over the same machine is a way to
  // edit a definition that another one is already saving.
  const [dialog, setDialog] = useState(null);
  const [recipes, setRecipes] = useState([]);
  const [images, setImages] = useState(() => client?.getVmImages?.(sessionId)?.images ?? []);
  const [status, setStatus] = useState(() => client?.getVms?.(sessionId) ?? null);
  const liveRef = useRef(true);

  // The workspace's machines: once now, then every two seconds while the tab is on screen. The same
  // read answers a dialog that could have changed them (the create dialog closes on success, so the
  // machine it made is in the list behind it without waiting for the next tick), which is why it is a
  // callback rather than a closure inside the effect.
  const loadVms = useCallback(async () => {
    const next = await (client?.loadVms?.(sessionId)?.catch?.(() => null) ?? Promise.resolve(null));
    if (liveRef.current && next) setStatus(next);
    return next;
  }, [client, sessionId]);

  useEffect(() => {
    liveRef.current = true;
    loadVms();
    const timer = setInterval(loadVms, POLL_MS);
    return () => {
      liveRef.current = false;
      clearInterval(timer);
    };
  }, [loadVms]);

  // The recipes and the media library: the panel lists both, so both are read when it mounts (and
  // again after a dialog that could have changed them closes).
  const loadRecipes = useCallback(async () => {
    const body = await (client?.loadVmRecipes?.(sessionId)?.catch?.(() => null) ?? Promise.resolve(null));
    if (body && Array.isArray(body.recipes)) setRecipes(body.recipes);
  }, [client, sessionId]);

  const loadImages = useCallback(async () => {
    const body = await (client?.loadVmImages?.(sessionId)?.catch?.(() => null) ?? Promise.resolve(null));
    if (body && Array.isArray(body.images)) setImages(body.images);
  }, [client, sessionId]);

  useEffect(() => {
    loadRecipes();
    loadImages();
  }, [loadRecipes, loadImages]);

  const vms = Array.isArray(status?.vms) ? status.vms : [];
  const selectedVm = vms.find((vm) => vm.id === selectedVmId) ?? null;
  const selectedRecipe = recipes.find((recipe) => recipe.id === selectedRecipeId) ?? null;
  const selectedImage = images.find((image) => image.id === selectedImageId) ?? null;
  const known = Boolean(status);
  const loading = !known && Boolean(sessionId);
  // A workspace with the switch off and a host without QEMU are the same shape here: the backend says
  // `available: false` for both, and its `reason` is the sentence to show instead of a dead toolbar.
  const unavailable = known && (!status.workspace || !status.available);
  const blockedReason = status?.reason ?? 'This workspace cannot run virtual machines.';

  // What **this host** offers the machines here (`specs/qemu-vms-specs.md` §0.2), said before anyone
  // presses Start rather than as a refusal afterwards:
  //
  //   * no usable KVM — a machine of the host's own architecture refuses to start (the harness does not
  //     silently emulate the architecture it is itself running on). The sentence is the backend's own
  //     (`native_needs_kvm`), so the browser does not restate the rule or have to know the host's
  //     architecture;
  //   * KVM but no nested virtualization — the machine runs, and a *guest* cannot run machines of its
  //     own, which is worth knowing before someone tries.
  const hostNote = !known || unavailable
    ? ''
    : status.kvm === false
      ? status.native_needs_kvm ?? ''
      : status.nested === false
        ? `Nested virtualization is off on this host (${status.nested_reason}), so a guest cannot run machines of its own.`
        : '';

  /// Run one state-changing request and show the backend's own sentence when it refuses. The answer's
  /// machine replaces the one in the list, so the row's state is the state the backend just reported.
  const run = async (promise, fallback = 'the request failed') => {
    setError('');
    setBusy(true);
    const result = await (promise?.catch?.((err) => ({ status: 'error', error: String(err) })) ?? Promise.resolve(null));
    setBusy(false);
    if (result && result.status === 'error') {
      setError(result.error || fallback);
      return null;
    }
    if (result?.vm) {
      const next = result.vm;
      setStatus((previous) => (previous
        ? {
            ...previous,
            vms: (previous.vms ?? []).some((vm) => vm.id === next.id)
              ? (previous.vms ?? []).map((vm) => (vm.id === next.id ? next : vm))
              : [...(previous.vms ?? []), next],
          }
        : previous));
    }
    return result;
  };

  /// Start a machine **and show it**: starting is watching it come up, and the display dialog is where
  /// that happens (`specs/virtual-machine-front-end.md` → *The dialog that runs the VM*). A start the
  /// backend refused opens nothing — its sentence is the whole answer.
  const start = async (vm) => {
    const result = await run(client?.startVm?.(sessionId, vm.id), `could not start ${vm.name}`);
    if (result?.vm) setDialog({ kind: 'display', vm: result.vm });
  };
  // Stop and restart ask first (the spec): both interrupt whatever the guest is doing, and a restart
  // is a power cycle — the disk survives it, but nothing inside the guest is told to shut down.
  const stop = async (vm) => {
    const ok = await confirm({
      title: `Stop ${vm.name}?`,
      message: 'The machine is asked to shut down, then killed if it does not. Its disk is untouched.',
      confirmLabel: 'Stop',
      danger: true,
    });
    if (!ok) return;
    await run(client?.stopVm?.(sessionId, vm.id), `could not stop ${vm.name}`);
  };
  const restart = async (vm) => {
    const ok = await confirm({
      title: `Restart ${vm.name}?`,
      message: 'The machine stops and starts again: its disk, and anything installed on it, is untouched.',
      confirmLabel: 'Restart',
    });
    if (!ok) return;
    await run(client?.resetVm?.(sessionId, vm.id), `could not restart ${vm.name}`);
  };
  const remove = async (vm) => {
    const ok = await confirm({
      title: `Delete ${vm.name}?`,
      message: vm.disk_bytes > 0
        ? `The definition goes, and its target disk (${formatBytes(vm.disk_bytes)}) is removed with it.`
        : 'The definition goes; the machine has no target disk yet.',
      confirmLabel: 'Delete',
      danger: true,
    });
    if (!ok) return;
    const gone = await run(client?.deleteVm?.(sessionId, vm.id, { deleteDisk: true }), `could not delete ${vm.name}`);
    if (gone && selectedVmId === vm.id) setSelectedVmId('');
  };

  const removeRecipe = async (recipe) => {
    const ok = await confirm({
      title: `Delete the recipe ${recipe.name}?`,
      message: 'Machines already created from it keep their own definition; only the template goes.',
      confirmLabel: 'Delete',
      danger: true,
    });
    if (!ok) return;
    const gone = await run(client?.deleteVmRecipe?.(sessionId, recipe.id), `could not delete ${recipe.name}`);
    if (gone) {
      if (selectedRecipeId === recipe.id) setSelectedRecipeId('');
      await loadRecipes();
    }
  };

  const removeImage = async (image) => {
    const inUse = Array.isArray(image.in_use_by) ? image.in_use_by : [];
    if (inUse.length > 0) {
      setError(`${image.name} is in use by ${inUse.join(', ')}: remove those machines first, or upload another copy.`);
      return;
    }
    const ok = await confirm({
      title: `Remove ${image.name}?`,
      message: 'The file is deleted from the harness library; machines already overlaid from it keep their disks.',
      confirmLabel: 'Remove',
      danger: true,
    });
    if (!ok) return;
    const gone = await run(client?.deleteVmImage?.(sessionId, image.id), `could not remove ${image.name}`);
    if (gone) {
      if (selectedImageId === image.id) setSelectedImageId('');
      await loadImages();
    }
  };

  /// What a toolbar button may do, given what is selected. Disabled buttons keep their hint, so the
  /// reason a control is unavailable is still readable (the state chip says `running`, `stopped`…).
  const vmRunning = selectedVm?.state === 'running';
  // Every action here goes through the VM API, so the workspace's switch (or a host without QEMU)
  // disables all of them, not just the machine ones: the backend refuses the recipe and image routes
  // for the same reason, and a button that can only fail should say why by being unavailable.
  const blocked = unavailable || loading;
  const vmBusy = busy || blocked || !selectedVm;
  const toolbar = (() => {
    if (sub === 'vms') {
      return (
        <>
          <Action icon="create" label="Create a machine" onClick={() => setDialog({ kind: 'create' })} disabled={busy || blocked} />
          <Action icon="start" label="Start the selected machine" onClick={() => start(selectedVm)} disabled={vmBusy || vmRunning} />
          <Action icon="stop" label="Stop the selected machine" onClick={() => stop(selectedVm)} disabled={vmBusy || !vmRunning} />
          <Action icon="restart" label="Restart the selected machine" onClick={() => restart(selectedVm)} disabled={vmBusy} />
          <Action icon="screen" label="Show the running machine" onClick={() => setDialog({ kind: 'display', vm: selectedVm })} disabled={vmBusy || !vmRunning} />
          <Action icon="info" label="Machine information" onClick={() => setDialog({ kind: 'info', vm: selectedVm })} disabled={vmBusy} />
          <Action icon="edit" label="Configure the selected machine" onClick={() => setDialog({ kind: 'edit', vm: selectedVm })} disabled={vmBusy} />
          <Action icon="remove" label="Delete the selected machine" danger onClick={() => remove(selectedVm)} disabled={vmBusy} />
        </>
      );
    }
    if (sub === 'recipes') {
      return (
        <>
          <Action icon="create" label="Create a recipe" onClick={() => setDialog({ kind: 'recipes' })} disabled={busy || blocked} />
          <Action icon="edit" label="Edit the selected recipe" onClick={() => setDialog({ kind: 'recipes', editId: selectedRecipeId })} disabled={!selectedRecipe || blocked} />
          <Action icon="remove" label="Delete the selected recipe" danger onClick={() => removeRecipe(selectedRecipe)} disabled={!selectedRecipe || busy || blocked} />
        </>
      );
    }
    return (
      <>
        <Action icon="create" label="Add an image" onClick={() => setDialog({ kind: 'images' })} disabled={busy || blocked} />
        <Action icon="edit" label="Edit the selected image" onClick={() => setDialog({ kind: 'images', editId: selectedImageId })} disabled={!selectedImage || blocked} />
        <Action icon="remove" label="Remove the selected image" danger onClick={() => removeImage(selectedImage)} disabled={!selectedImage || busy || blocked} />
      </>
    );
  })();

  return (
    <div className="vmpanel">
      <div className="vmpanel__tabs" role="tablist" aria-label="Virtual machines sections">
        {SUB_TABS.map((entry) => (
          <button
            key={entry.id}
            type="button"
            role="tab"
            aria-selected={sub === entry.id}
            className={`vmpanel__tab${sub === entry.id ? ' vmpanel__tab--active' : ''}`}
            onClick={() => setSub(entry.id)}
          >
            {entry.label}
          </button>
        ))}
      </div>

      <div className="vmpanel__toolbar" role="toolbar" aria-label={`${SUB_TABS.find((entry) => entry.id === sub)?.label} actions`}>
        {toolbar}
        <span className="vmpanel__summary">
          {loading
            ? 'Checking…'
            : unavailable
              ? blockedReason
              : sub === 'vms'
                ? `${vms.filter((vm) => vm.state === 'running').length} of ${vms.length} machines are up`
                : sub === 'recipes'
                  ? `${recipes.length} recipe${recipes.length === 1 ? '' : 's'}`
                  : `${images.length} image${images.length === 1 ? '' : 's'}`}
        </span>
      </div>

      {error ? <p className="vmpanel__error" role="alert">{error}</p> : null}

      {hostNote ? <p className="vmpanel__note" role="status">{hostNote}</p> : null}

      <div className="vmpanel__body">
        {unavailable || loading ? (
          <p className="vmpanel__empty">
            {loading ? 'Reading this workspace’s machine support…' : blockedReason}
          </p>
        ) : sub === 'vms' ? (
          vms.length === 0 ? (
            <p className="vmpanel__empty">
              No machines yet. <button type="button" className="vmpanel__link" onClick={() => setDialog({ kind: 'create' })}>Create one</button>{' '}
              from a recipe.
            </p>
          ) : (
            <ul className="vmpanel__list" aria-label="Machines">
              {vms.map((vm) => (
                <li key={vm.id}>
                  {/* **The name, and only the name** (the spec): the state is a chip whose tooltip and
                      accessible name say it, and everything else is a button away. */}
                  <button
                    type="button"
                    className={`vmpanel__row${vm.id === selectedVmId ? ' vmpanel__row--active' : ''}`}
                    aria-current={vm.id === selectedVmId}
                    onClick={() => setSelectedVmId(vm.id)}
                  >
                    <span className="vmpanel__name">{vm.name}</span>
                    <span
                      className={`vmpanel__chip vmpanel__chip--${vm.state}`}
                      title={vm.state === 'running' ? 'running' : vm.state}
                      aria-label={`state: ${vm.state}`}
                    />
                  </button>
                </li>
              ))}
            </ul>
          )
        ) : sub === 'recipes' ? (
          recipes.length === 0 ? (
            <p className="vmpanel__empty">
              No recipes yet. <button type="button" className="vmpanel__link" onClick={() => setDialog({ kind: 'recipes' })}>Write one</button>{' '}
              — a machine is created from a recipe.
            </p>
          ) : (
            <ul className="vmpanel__list" aria-label="Recipes">
              {recipes.map((recipe) => (
                <li key={recipe.id}>
                  <button
                    type="button"
                    className={`vmpanel__row${recipe.id === selectedRecipeId ? ' vmpanel__row--active' : ''}`}
                    aria-current={recipe.id === selectedRecipeId}
                    onClick={() => setSelectedRecipeId(recipe.id)}
                  >
                    <span className="vmpanel__name">{recipe.name}</span>
                  </button>
                </li>
              ))}
            </ul>
          )
        ) : images.length === 0 ? (
          <p className="vmpanel__empty">
            The harness library is empty. <button type="button" className="vmpanel__link" onClick={() => setDialog({ kind: 'images' })}>Add an image</button>{' '}
            to install from.
          </p>
        ) : (
          <ul className="vmpanel__list" aria-label="Images">
            {images.map((image) => (
              <li key={image.id}>
                <button
                  type="button"
                  className={`vmpanel__row${image.id === selectedImageId ? ' vmpanel__row--active' : ''}`}
                  aria-current={image.id === selectedImageId}
                  onClick={() => setSelectedImageId(image.id)}
                >
                  <span className="vmpanel__name">{image.name}</span>
                </button>
              </li>
            ))}
          </ul>
        )}
      </div>

      {confirmation}

      {dialog?.kind === 'display' && dialog.vm ? (
        <VmModal
          client={client}
          sessionId={sessionId}
          focusVm={dialog.vm.id}
          solo
          onClose={() => setDialog(null)}
        />
      ) : null}

      {dialog?.kind === 'create' ? (
        /* The panel's Create button opens **the form**, not the manager: the list it would have shown
           is the one behind this dialog (`solo`), and creating a machine closes the dialog — the new
           machine belongs in that list, which `onChanged` reads again right away. */
        <VmModal
          client={client}
          sessionId={sessionId}
          initialMode="create"
          solo
          onClose={() => setDialog(null)}
          onChanged={loadVms}
        />
      ) : null}

      {dialog?.kind === 'info' && dialog.vm ? (
        <VmInfoModal vm={dialog.vm} onClose={() => setDialog(null)} />
      ) : null}

      {dialog?.kind === 'edit' && dialog.vm ? (
        <VmEditModal
          client={client}
          sessionId={sessionId}
          vm={dialog.vm}
          onClose={() => setDialog(null)}
          onChanged={(saved) => {
            if (saved) {
              setStatus((previous) => (previous
                ? { ...previous, vms: (previous.vms ?? []).map((vm) => (vm.id === saved.id ? saved : vm)) }
                : previous));
            }
          }}
        />
      ) : null}

      {dialog?.kind === 'recipes' ? (
        <VmRecipesModal
          client={client}
          sessionId={sessionId}
          editRecipeId={dialog.editId ?? ''}
          onClose={() => setDialog(null)}
          onChanged={() => loadRecipes()}
        />
      ) : null}

      {dialog?.kind === 'images' ? (
        <VmImagesModal
          client={client}
          sessionId={sessionId}
          editImageId={dialog.editId ?? ''}
          onClose={() => setDialog(null)}
          onChanged={() => loadImages()}
        />
      ) : null}

    </div>
  );
}
