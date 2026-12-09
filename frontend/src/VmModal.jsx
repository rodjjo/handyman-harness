// The VM manager: the workspace's QEMU machines, and the console of the selected one.
//
// It is the Tool box's *Running VMs* button's destination (`specs/qemu-vms-specs.md` §6.2). One
// modal, three regions, borrowing the desktop viewer's layout (`DesktopModal.jsx`): a header with
// the selected machine's name and state; a body with the machine list above the
// console; and a footer with the state-changing actions (Start/Stop, Reset, Disks, Delete) so the
// operator never has to leave the terminal to reboot a machine. The list stays visible so a machine
// that failed to start can be started again without hunting for it.
//
// The console is a **terminal** — `xterm.js`, in `VmConsole.jsx` — not a `<pre>` with a line box under
// it: the guest's output and the operator's keystrokes are one surface (`§5`), so a prompt answers,
// `Ctrl+C` interrupts, and a program's colours are its own. What the guest printed while the pane was
// closed is kept by the harness (a bounded scrollback per machine) and replayed when it opens again.
// The view is **view-only** until the operator flips *Controls on*, exactly the desktop viewer's toggle
// semantics, so a stray keystroke cannot disturb a guest the agent is working in.
//
// The modal polls `GET /api/vms?session_id=…` every 2 s while it is open, and stops when it closes
// or unmounts: a manager that showed a stale state would be worse than no manager.

import { useEffect, useState } from 'react';
import { failureOutput, failureReason, formatBytes, formatNetwork, formatPorts, formatPortSpecs, isX86Arch, parsePortSpecs, vmMedia } from './vm.js';
import { useConfirmation } from './ConfirmDialog.jsx';
import { useVmScreen } from './useVmScreen.js';
import { useVmStatus } from './useVmStatus.js';
import VmForm from './VmForm.jsx';
import VmRecipesModal from './VmRecipesModal.jsx';
import VmConsole from './VmConsole.jsx';

/// What the console strip says about how the text is arriving. "Live" is the websocket; "polling"
/// is the fallback, and saying which one it is tells the operator why typing may lag.
const CONSOLE_STATE_TEXT = {
  connecting: 'connecting to the console…',
  live: 'live console',
  polling: 'console polling every 1.5 s',
  idle: 'no machine selected',
};

/// What the screen pane says. A guest that has not drawn yet is a different fact from one whose
/// viewer has not connected, and different again from a machine that is not running.
const SCREEN_STATE_TEXT = {
  idle: 'no screen',
  connecting: 'connecting to the screen…',
  connected: 'live screen',
  error: 'the screen is unavailable',
};

/// What the modal says when the guest is using neither pane: a machine that has not drawn to its
/// screen and has not written to its serial line is a real state (`§6.2`), not a broken viewer.
const NO_PANE_TEXT =
  'not using the display — this guest is not drawing to a screen and is not writing to its serial ' +
  'console yet';

export * from './vm.js';

/// The two things this dialog does, at the front (`§6.2`): run a machine that exists, or define a
/// new one. A machine is now defined **from a recipe** — the recipes dialog is where one is written
/// — so the create pane is a recipe picker and the resources that recipe names.
const MODES = [
  { id: 'run', label: 'Run an existing machine' },
  { id: 'create', label: 'Create a new machine' },
];

const EMPTY_FORM = {
  name: '',
  recipe: '',
  diskGb: '',
  memoryMb: '',
  cpus: '',
  // A TPM 2.0 for this machine (`§3.7`). Off unless asked for, and only offered where this host can
  // actually emulate one.
  tpm: false,
  // The host directory the guest may mount, read-write (`§3.8`). Empty unless asked for: there is no
  // default share, and the deployment names the one directory shares may come from.
  share: '',
  // The **guest's** keyboard layout (`§3.6.1`): a QEMU keymap name. Empty means `en-us`, and it is the
  // guest's, not the operator's — the operator may switch their own keyboard at will.
  keyboard: '',
  // The **port mappings** (`§4.3`), in the API's list spelling (`2222:22`, `0.0.0.0:8080:80`,
  // `5353:53/udp`): the harness's own listeners, the only way anything reaches a guest. They are edited
  // in the same table the settings dialog uses (`VmPortsField`), not typed one per line.
  ports: [],
  // An **installation image inside this machine's workspace** (`§1.4`), relative to it: the medium the
  // first boot attaches *instead of* the recipe's, which is how a machine installs from something an
  // agent downloaded or generated. Empty means "whatever the recipe names".
  installerPath: '',
};

/// `solo` is what the two **Virtual machines tab** flows open it with: the panel is the machine list and
/// the toolbar is the panel's, so this modal is *only* its body — one machine's display, or the create
/// form — with no mode switch, no list, no manager footer and the editing panels left to
/// `VmEditModal` (`specs/virtual-machine-front-end.md` → *The dialog that runs the VM*).
export default function VmModal({
  client,
  sessionId = '',
  onClose,
  focusVm = '',
  solo = false,
  initialMode = 'run',
  onChanged,
}) {
  const { status, vms, error, setError, busy, run } = useVmStatus(client, sessionId);
  const [selectedId, setSelectedId] = useState(focusVm);
  const [controls, setControls] = useState(false);
  const [maximized, setMaximized] = useState(false);
  // Which half of the dialog is showing: the machines that exist, or the form that defines a new
  // one. The switch is the first thing in the body, because "run" and "create" are the only two
  // things this dialog does.
  const [mode, setMode] = useState(initialMode);
  const [showRecipes, setShowRecipes] = useState(false);
  const [showDisks, setShowDisks] = useState(false);
  const [showShare, setShowShare] = useState(false);
  const [shareDraft, setShareDraft] = useState('');
  const [memoryDraft, setMemoryDraft] = useState('');
  const [cpusDraft, setCpusDraft] = useState('');
  const [keyboardDraft, setKeyboardDraft] = useState('');
  const [portsDraft, setPortsDraft] = useState('');
  const [installerPathDraft, setInstallerPathDraft] = useState('');
  const [diskGb, setDiskGb] = useState('20');
  const [form, setForm] = useState(EMPTY_FORM);
  const [images, setImages] = useState(() => client?.getVmImages?.(sessionId)?.images ?? []);
  const [recipes, setRecipes] = useState([]);
  // How the console is arriving — the terminal pane owns the connection and says so (`VmConsole.jsx`),
  // because the strip is the operator's answer to "why is typing slow / is this live?".
  const [consoleState, setConsoleState] = useState('idle');
  // Which pane of the selected machine is showing: its tty, its screen, or neither — the last when
  // the guest is using no pane at all. The desktop viewer's two modes (watch, then drive) are the
  // same toggle here.
  const [view, setView] = useState('console');
  // What the **guest** is using (`§6.2`): a machine always has a screen, and it writes to its serial line
  // only if its own system was told to. Both panes are offered on that answer — `screen.available` and
  // `console.available` — rather than on a choice made at creation, which is why there is no display to
  // pick any more. A client that cannot answer (an older one, a test double) is taken at its word and
  // both panes are offered; the harness's own gates still decide what a tool call may do.
  const [panes, setPanes] = useState(null);
  const { confirm, dialog } = useConfirmation();

  const selected = vms.find((vm) => vm.id === selectedId) ?? null;

  // Keep the selection on a machine that still exists, and pick one when there is none: the
  // console and the footer actions always act on something the operator can see.
  useEffect(() => {
    if (vms.length === 0) {
      if (selectedId) setSelectedId('');
      return;
    }
    if (!vms.some((vm) => vm.id === selectedId)) setSelectedId(vms[0].id);
  }, [vms, selectedId]);

  // What the selected machine opens on. There is no display to choose any more (`§3.6`): the screen
  // is always there, so it opens on the screen once the guest draws to it, and on the console when
  // the guest writes to its serial line instead. A guest that does neither gets neither pane.
  // No answer yet (or no endpoint) means both are offered: the harness's gates still decide what a tool
  // call may do, and a dialog that hid a pane the guest *is* using would be the worse mistake.
  const screenAvailable = panes ? panes.available !== false : true;
  const consoleAvailable = panes?.console ? panes.console.available !== false : true;
  const showScreen = view === 'screen' && screenAvailable;
  const showConsole = view === 'console' && consoleAvailable;
  useEffect(() => {
    if (screenAvailable) setView('screen');
    else if (consoleAvailable) setView('console');
    else setView('none');
  }, [selected?.id, screenAvailable, consoleAvailable]);

  // Ask whether the selected machine's guest is drawing to its screen, and keep asking: a guest starts
  // drawing when its bootloader or its desktop starts, which can be minutes after the machine does.
  useEffect(() => {
    if (!selected?.id) {
      setPanes(null);
      return undefined;
    }
    let live = true;
    const ask = async () => {
      const answer = await (client?.getVmScreen?.(sessionId, selected.id)?.catch?.(() => null) ?? Promise.resolve(null));
      if (live) setPanes(answer ?? null);
    };
    ask();
    const timer = setInterval(ask, 4000);
    return () => {
      live = false;
      clearInterval(timer);
    };
  }, [client, sessionId, selected?.id, selected?.state]);

  // The screen of the selected machine, when it is a graphical one and the Screen pane is showing.
  // The viewer owns its socket, its connection and the state it reports (`useVmScreen.js`);
  // `paneShown` is the *run* half of the dialog, because the surface it paints into only exists there.
  const { screenRef, screenState, screenError, screenRatio, focusScreen, applyControls } = useVmScreen({
    client,
    sessionId,
    selected,
    paneShown: mode === 'run' && showScreen,
    controls,
  });

  // Watch, or drive. The relay decides what a viewer may send, so taking control is a message to it
  // (`{"control":true}`) as well as a flag noVNC honours.
  const toggleControls = () => {
    const next = !controls;
    setControls(next);
    applyControls(next);
  };

  // Load what the create pane needs when it opens: the recipes (a machine is defined from one) and
  // the media library (so a recipe that names media the library does not have yet can say so, and
  // the recipes dialog has the same view of it).
  useEffect(() => {
    if (mode !== 'create') return undefined;
    let live = true;
    const fromStore = client?.getVmImages?.(sessionId)?.images;
    if (Array.isArray(fromStore)) setImages(fromStore);
    client?.loadVmImages?.(sessionId)
      ?.then?.((body) => { if (live && Array.isArray(body?.images)) setImages(body.images); })
      ?.catch?.(() => {});
    client?.loadVmRecipes?.(sessionId)
      ?.then?.((body) => { if (live && Array.isArray(body?.recipes)) setRecipes(body.recipes); })
      ?.catch?.(() => {});
    return () => { live = false; };
  }, [mode, client, sessionId]);

  // Escape closes, like every other modal here — except while the controls are on (then the
  // keyboard is the guest's) and except while a confirmation is up (that dialog owns Escape).
  useEffect(() => {
    const onKey = (event) => {
      if (event.key !== 'Escape' || controls) return;
      if (document.querySelector('.modal-overlay--confirm')) return;
      if (maximized) setMaximized(false);
      else onClose?.();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [controls, maximized, onClose]);

  const start = (vm) => run(client?.startVm?.(sessionId, vm.id), `could not start ${vm.name}`);
  const stop = (vm) => run(client?.stopVm?.(sessionId, vm.id), `could not stop ${vm.name}`);

  const reset = async (vm) => {
    const ok = await confirm({
      title: `Reset ${vm.name}?`,
      message: 'The machine stops and starts again. Its disk, and anything installed on it, is untouched.',
      confirmLabel: 'Reset',
    });
    if (!ok) return;
    await run(client?.resetVm?.(sessionId, vm.id), `could not reset ${vm.name}`);
  };

  const remove = async (vm) => {
    // The confirmation names the disk: deleting a machine deletes its target disk with it, and
    // that is the part an operator would miss.
    const ok = await confirm({
      title: `Delete ${vm.name}?`,
      message: vm.disk_bytes > 0
        ? `The definition goes, and its target disk (${formatBytes(vm.disk_bytes)}) is removed with it.`
        : 'The definition goes; the machine has no target disk yet.',
      confirmLabel: 'Delete',
      danger: true,
    });
    if (!ok) return;
    await run(client?.deleteVm?.(sessionId, vm.id, { deleteDisk: true }), `could not delete ${vm.name}`);
  };


  /// Give a stopped machine a TPM, or take it away (`PATCH /api/vms/{id}`). Like the screen, it is a
  /// device on the machine's bus — part of how QEMU is started — so it changes only while stopped
  /// (`§3.7`). The backend refuses one the guest's bus cannot carry, or a host without `swtpm`.
  const setTpm = (vm) => {
    if (!vm) return;
    run(
      client?.updateVm?.(sessionId, vm.id, { tpm: !vm.tpm }),
      `could not change ${vm.name}'s TPM`,
    );
  };

  /// Edit a stopped machine's own attributes (`PATCH /api/vms/{id}`): memory, CPUs, the shared folder
  /// and the published ports — everything the operator asked to change after creation. They are facts
  /// of how the machine is started, so the backend refuses them while it runs; an empty folder means
  /// "no share", an empty number means "leave it alone", and the Ports field **replaces** the whole
  /// list (an empty one clears it, `§4.3`).
  const saveEdits = (vm) => {
    if (!vm) return;
    const changes = { share: shareDraft.trim() };
    // Only when it was touched: the panel is prefilled with the stored mappings, and the API replaces
    // the list it is given — so an untouched field must not be sent as an empty list.
    const ports = parsePortSpecs(portsDraft);
    if (ports.join('\n') !== formatPortSpecs(vm.ports)) changes.ports = ports;
    // Only when it was touched, and an emptied field **clears** it (the API reads an empty value as
    // "clear", not as "leave it alone"), which is how a machine goes back to the medium its recipe
    // names. An untouched field must not send that clear by accident.
    const installerPath = installerPathDraft.trim();
    if (installerPath !== (vm.installer_path ?? '')) changes.installer_path = installerPath;
    // Only when it was touched: an empty field means "leave the layout as it is" here, because a
    // machine's layout is a declaration the operator may not have made yet (the dialog shows `en-us`).
    if (keyboardDraft.trim() !== (vm.keyboard ?? '')) changes.keyboard = keyboardDraft.trim();
    if (memoryDraft.trim() !== '') changes.memory_mb = Number(memoryDraft);
    if (cpusDraft.trim() !== '') changes.cpus = Number(cpusDraft);
    run(client?.updateVm?.(sessionId, vm.id, changes), `could not change ${vm.name}`);
  };

  /// Open the edit panel on `vm`, with its current values in the fields.
  const openEdits = (vm) => {
    if (!vm) return;
    setMemoryDraft(String(vm.memory_mb ?? ''));
    setCpusDraft(String(vm.cpus ?? ''));
    setShareDraft(vm.share ?? '');
    setKeyboardDraft(vm.keyboard ?? '');
    setPortsDraft(formatPortSpecs(vm.ports));
    setInstallerPathDraft(vm.installer_path ?? '');
    setShowShare(true);
  };

  const createDisk = () => {
    if (!selected) return;
    run(client?.createVmDisk?.(sessionId, selected.id, { sizeGb: Number(diskGb) }), 'could not create the disk');
  };

  const openNew = () => {
    setForm(EMPTY_FORM);
    setError('');
    setMode('create');
  };

  const create = async (event) => {
    event.preventDefault();
    const name = form.name.trim();
    if (name === '') {
      setError('The machine needs a name.');
      return;
    }
    // A recipe is the definition: architecture, media and resources come from it, and the numbers
    // the operator leaves blank stay the recipe's (so an override is deliberate).
    if (!form.recipe) {
      setError('Pick a recipe: a machine is defined from one. New recipe… writes one.');
      return;
    }
    const spec = { name, recipe: form.recipe };
    if (form.diskGb !== '') spec.disk_gb = Number(form.diskGb);
    if (form.memoryMb !== '') spec.memory_mb = Number(form.memoryMb);
    if (form.cpus !== '') spec.cpus = Number(form.cpus);
    if (form.tpm) spec.tpm = true;
    if (form.share.trim() !== '') spec.share = form.share.trim();
    if (form.keyboard.trim() !== '') spec.keyboard = form.keyboard.trim();
    // The published ports (`§4.3`), already in the list spelling the API takes; no `ports` at all when
    // the operator asked for none.
    if (form.ports.length > 0) spec.ports = form.ports;
    // The installation image the workspace holds (`§1.4`), when one is named: it wins over the medium
    // the recipe names, and it need not exist yet — the start is what requires it.
    if (form.installerPath.trim() !== '') spec.installer_path = form.installerPath.trim();
    const result = await run(client?.createVm?.(sessionId, spec), 'the machine could not be created');
    if (result?.vm) {
      setSelectedId(result.vm.id);
      // What is *behind* the form decides what happens next. Opened from the panel's machine list
      // (`solo`), creating is the whole errand and the dialog closes: the list is where the machine
      // belongs, and it is read again so the new row is there at once. The manager half has no list
      // behind it — it *is* the list — so it switches to the machine it just made.
      onChanged?.();
      if (solo) onClose?.();
      else setMode('run');
    }
  };

  const running = selected?.state === 'running' || selected?.state === 'starting';
  const networkLine = formatNetwork(selected);

  // The control gate, in one place: the bar and the maximized bar both carry it, and it is the same
  // gate as the desktop viewer's — the console and the screen take input only after the operator asks
  // for it, so watching a guest the agent is driving cannot disturb it.
  const controlsButton = (
    <button
      type="button"
      className={`vm__controls${controls ? ' vm__controls--on' : ''}`}
      aria-pressed={controls}
      aria-label={controls ? 'Disable console control' : 'Enable console control'}
      title={
        controls
          ? 'Typing and the pointer reach the guest. Click to go back to view-only.'
          : 'View only — typing and the pointer do not reach the guest. Click to take control.'
      }
      onClick={toggleControls}
    >
      {controls ? 'Controls on' : 'View only'}
    </button>
  );

  return (
    <div className="modal-overlay modal-overlay--vm" role="dialog" aria-modal="true" aria-label="Virtual machines">
      <div className="vm__scrim" onClick={onClose} aria-hidden="true" />
      {/* Two dialogs, two shapes. **Creating** a machine is a form: 80% of the window tall and only
          20% wider than that, because the fields are a grid and the screen-width dialog it used to be
          left two thirds of itself empty. **Running** one is a display: 80% tall still, and as wide as
          the guest's own screen — never narrower than it is tall — so the picture is the dialog's
          shape rather than a letterboxed strip inside it. */}
      <div
        className={`modal modal--vm${solo && mode === 'create' ? ' modal--vm--form' : ''}${
          solo && mode === 'run' ? ' modal--vm--run' : ''
        }${maximized ? ' modal--vm--maximized' : ''}`}
        style={{ '--vm-screen-ratio': String(screenRatio || 1) }}
      >
        <header className={`modal__header${solo ? ' vm__bar' : ''}`}>
          {maximized && solo ? (
            /* Maximized, the bar is **one thin line**: the control gate and the way back. The display
               gets every other pixel (`specs/virtual-machine-front-end.md` → *The dialog that runs the
               VM*), which is why the state row and the pane tabs are not drawn at all while it is up. */
            <>
              {controlsButton}
              <button
                type="button"
                className="vm__maximize"
                aria-pressed
                aria-label="Restore the VM view"
                onClick={() => setMaximized(false)}
              >
                Restore
              </button>
            </>
          ) : (
          <>
          <h2 className="modal__title">
            {mode === 'create' ? 'New machine' : selected ? selected.name : 'Virtual machines'}
          </h2>
          {/* The chip says what the machine is **not**: this dialog is the running machine's own view
              (it is opened by starting one, or by *Show the running machine*), so a chip reading
              "running" told the operator what the screen in front of them already says. A machine that
              stopped, failed or is still starting under them is news, and that is what it shows. */}
          {mode === 'run' && selected && selected.state !== 'running' ? (
            <span className={`vm__state vm__state--${selected.state}`} aria-live="polite">{selected.state}</span>
          ) : null}
              {mode === 'run' && (screenAvailable || consoleAvailable) ? (
                <div className="vm__view-tabs" role="tablist" aria-label="Machine view">
                  {screenAvailable ? (
                    <button
                      type="button"
                      role="tab"
                      aria-selected={view === 'screen'}
                      className={`vm__view-tab${view === 'screen' ? ' vm__view-tab--on' : ''}`}
                      onClick={() => setView('screen')}
                    >
                      Screen
                    </button>
                  ) : null}
                  {consoleAvailable ? (
                    <button
                      type="button"
                      role="tab"
                      aria-selected={view === 'console'}
                      className={`vm__view-tab${view === 'console' ? ' vm__view-tab--on' : ''}`}
                      onClick={() => setView('console')}
                    >
                      Console
                    </button>
                  ) : null}
                </div>
              ) : null}
          {/* View-only and maximize are the **display's** controls: there is nothing to watch or to
              enlarge while the operator is filling in a form (`mode === 'create'`), so the bar is the
              title and the way out. */}
          {mode === 'run' ? (
          <>
          {controlsButton}
          <button
            type="button"
            className="vm__maximize"
            aria-pressed={maximized}
            aria-label={maximized ? 'Restore the VM view' : 'Maximize the VM view'}
            onClick={() => setMaximized((value) => !value)}
          >
            {maximized ? 'Restore' : 'Maximize'}
          </button>
          </>
          ) : null}
          <button type="button" className="modal__close" onClick={onClose} aria-label="Close virtual machines">×</button>
          </>
          )}
        </header>

        <div className="modal__body vm__body">
          {/* The front of the dialog: run a machine that exists, or define a new one. Everything
              below belongs to one of the two. */}
          {solo ? null : (
          <div className="vm__modes" role="tablist" aria-label="What do you want to do?">
            {MODES.map((entry) => (
              <button
                key={entry.id}
                type="button"
                role="tab"
                aria-selected={mode === entry.id}
                className={`vm__mode${mode === entry.id ? ' vm__mode--on' : ''}`}
                onClick={() => setMode(entry.id)}
              >
                {entry.label}
              </button>
            ))}
            {/* The recipe **book** — the list and the add/edit/remove buttons — is the Virtual
                machines tab's Recipe list now; what a machine needs from here is one new recipe, so
                this opens the form (`VmRecipesModal` with no recipe selected). */}
            <button
              type="button"
              className="vm__recipes-open"
              title="Write a recipe: a machine is defined from one"
              onClick={() => setShowRecipes(true)}
            >
              New recipe…
            </button>
          </div>
          )}

          {mode === 'run' && !solo ? (
          <section className="vm__machines" aria-label="Machines">
            <div className="vm__machines-head">
              <span className="vm__machines-title">Machines ({vms.length})</span>
            </div>

            {vms.length === 0 ? (
              <p className="vm__empty">
                No machines yet. <button type="button" className="vm__inline-link" onClick={openNew}>Create one</button>{' '}
                from a recipe.
              </p>
            ) : (
              <ul className="vm__list">
                {vms.map((vm) => (
                  <li key={vm.id} className={`vm__row${vm.id === selectedId ? ' vm__row--active' : ''}`}>
                    <div className="vm__row-main">
                      <button type="button" className="vm__row-name" onClick={() => setSelectedId(vm.id)}>
                        {vm.name}
                      </button>
                      <span className="vm__row-spec" title="Base image or installer">{vmMedia(vm)}</span>
                      <span className={`vm__state vm__state--${vm.state}`}>{vm.state}</span>
                      <span className="vm__row-spec" title="Accelerator">{vm.accel ?? '—'}</span>
                      <span className="vm__row-spec" title="Network mode">{vm.network ?? '—'}</span>
                      <span className="vm__row-spec" title="Address">{vm.ip ?? 'no address'}</span>
                      <span className="vm__row-spec" title="IPv6 address">{vm.ip6 ?? 'no IPv6'}</span>
                      <span className="vm__row-spec" title="Ports">{formatPorts(vm.ports)}</span>
                      <span className="vm__row-spec" title="Disk usage">{formatBytes(vm.disk_bytes)}</span>
                      {/* A failed machine's reason, in the list: the whole note (with QEMU's own last
                          words) is the tooltip, and the pane shows it in full. */}
                      {vm.error ? (
                        <span className="vm__row-error" title={vm.error}>{failureReason(vm.error)}</span>
                      ) : null}
                    </div>
                    <div className="vm__row-actions">
                      <button type="button" onClick={() => start(vm)} disabled={busy || vm.state === 'running'}>Start</button>
                      <button type="button" onClick={() => stop(vm)} disabled={busy || vm.state !== 'running'}>Stop</button>
                      <button type="button" onClick={() => reset(vm)} disabled={busy}>Reset</button>
                      <button type="button" onClick={() => setSelectedId(vm.id)}>Console</button>
                      <button type="button" className="vm__delete" onClick={() => remove(vm)} disabled={busy}>Delete</button>
                    </div>
                  </li>
                ))}
              </ul>
            )}
          </section>
          ) : null}

          {mode === 'create' ? (
            <VmForm
              form={form}
              setForm={setForm}
              recipes={recipes}
              status={status}
              busy={busy}
              onSubmit={create}
              onOpenRecipes={() => setShowRecipes(true)}
            />
          ) : null}


          {mode === 'run' ? (
          <section className="vm__console" aria-label="Machine view">
            {/* The tabs are decided by what the **guest** is using, not by a choice made when the
                machine was defined (`§3.6`): every machine has a screen, and a guest that never
                touches `ttyS0` gets no Console tab to click into a pane that will stay silent. */}
            {/* The state row is the bar's second line — the screen's own condition and the machine's
                addresses. Maximized, it is not drawn: the operator asked for one thin bar and every
                other pixel to the display, and a screen that is connecting says so in its own pane
                (`.vm__screen-note`). A **failure** still shows, because it is not in here. */}
            {maximized ? null : (
            <div className="vm__console-head">
              <span className="vm__console-state">
                {selected?.error
                  ? 'the machine failed to start'
                  : showScreen
                    ? SCREEN_STATE_TEXT[screenState] ?? screenState
                    : showConsole
                      /* How the bytes are arriving, and — because the terminal swallows keystrokes until
                         the operator hands them over — where typing stands. Without the second half, a
                         view-only terminal answers nothing and looks broken. */
                      ? `${CONSOLE_STATE_TEXT[consoleState] ?? consoleState}${
                          controls ? ' · typing into the guest' : ' · view only — press “Controls” to type'
                        }`
                      : NO_PANE_TEXT}
              </span>
              {networkLine ? (
                <span className="vm__network" title="Addresses, the built-in NAT table and the IPv6 counters">
                  {networkLine}
                </span>
              ) : null}
            </div>
            )}
            {/* Why it is not running, with the machine's own last words: a `failed` chip on its own
                was the whole message, and the reason was already in the status (`§9`). */}
            {selected?.error ? (
              <div className="vm__failure" role="alert">
                <p className="vm__failure-why">{failureReason(selected.error)}</p>
                {failureOutput(selected.error) ? (
                  <pre className="vm__failure-log">{failureOutput(selected.error)}</pre>
                ) : null}
              </div>
            ) : null}
            {showScreen ? (
              <div className="vm__screen">
                {/* Focusable, and clicking it focuses it: noVNC's keyboard lives on this element, so a
                    screen the operator is driving has to be able to hold the keyboard (`§6.2`). */}
                <div
                  ref={screenRef}
                  className="vm__screen-surface"
                  aria-label="Machine screen"
                  tabIndex={0}
                  onClick={focusScreen}
                />
                {screenState !== 'connected' ? (
                  <p className="vm__screen-note">
                    {screenError
                      ? screenError
                      : selected?.state === 'running'
                        ? 'Connecting to the machine’s screen…'
                        : 'The machine is not running: start it to see its screen.'}
                  </p>
                ) : null}
              </div>
            ) : showConsole && selected ? (
              /* The tty is a **terminal** (`VmConsole.jsx`), not a log with a line box under it: the
                 guest's output and the operator's keystrokes are the same surface, and what the guest
                 printed while this pane was closed is replayed from the harness's own scrollback. It is
                 keyed on the machine so that selecting another one is a new terminal, never a buffer
                 from the machine before it. */
              <VmConsole
                key={selected.id}
                client={client}
                sessionId={sessionId}
                vmId={selected.id}
                controls={controls}
                onState={setConsoleState}
              />
            ) : (
              /* Neither pane: the machine is up (or getting there) and its guest has not used
                 either one yet — a bootloader draws within seconds, so this is usually the first
                 moments of a start, and the 2 s poll replaces it on its own. */
              <p className="vm__console-empty">{NO_PANE_TEXT}</p>
            )}
          </section>
          ) : null}

          {mode === 'run' && showDisks && !solo && selected ? (
            <section className="vm__disks" aria-label="Disks">
              <p className="vm__disks-line">
                Target disk: <strong>{formatBytes(selected.disk_bytes)}</strong>
                {selected.disk_gb ? ` (defined at ${selected.disk_gb} GB)` : ''}
              </p>
              {running ? (
                <p className="vm__form-note">Stop the machine before creating or replacing its disk.</p>
              ) : (
                <div className="vm__disks-form">
                  <label className="vm__field">
                    <span>Size (GB)</span>
                    <input
                      aria-label="Target disk size in GB"
                      type="number"
                      min="1"
                      value={diskGb}
                      onChange={(event) => setDiskGb(event.target.value)}
                    />
                  </label>
                  <button type="button" className="vm__create" onClick={createDisk} disabled={busy}>
                    {selected.disk_bytes ? 'Replace disk' : 'Create disk'}
                  </button>
                </div>
              )}
            </section>
          ) : null}

          {mode === 'run' && showShare && !solo && selected ? (
            <section className="vm__disks" aria-label="Edit machine">
              <p className="vm__disks-line">
                {selected.name}: {selected.memory_mb} MB · {selected.cpus} CPU
                {selected.installer_path ? ` · installs from ${selected.installer_path}` : ''}
                {selected.share ? ` · share ${selected.share}` : ''} · {formatPorts(selected.ports)}
              </p>
              <p className="vm__form-note">
                The guest mounts a shared folder read-write over 9p, as its root:{' '}
                <code>mount -t 9p -o trans=virtio,version=9p2000.L hostshare /mnt/host</code>
              </p>
              {running ? (
                <p className="vm__form-note">
                  Stop the machine before changing its memory, CPUs, shared folder, port mappings or
                  installation image: they are how the machine is started, and a medium is attached —
                  and a listener bound — when it starts.
                </p>
              ) : (
                <div className="vm__disks-form">
                  <label className="vm__field">
                    <span>Memory (MB)</span>
                    <input
                      aria-label="Memory in MB"
                      type="number"
                      min="128"
                      value={memoryDraft}
                      onChange={(event) => setMemoryDraft(event.target.value)}
                    />
                  </label>
                  <label className="vm__field">
                    <span>CPUs</span>
                    <input
                      aria-label="CPUs"
                      type="number"
                      min="1"
                      value={cpusDraft}
                      onChange={(event) => setCpusDraft(event.target.value)}
                    />
                  </label>
                  <label className="vm__field">
                    <span>Keyboard layout</span>
                    <input
                      aria-label="Keyboard layout to edit"
                      type="text"
                      placeholder="en-us"
                      value={keyboardDraft}
                      onChange={(event) => setKeyboardDraft(event.target.value)}
                    />
                  </label>
                  <label className="vm__field">
                    <span>Shared folder</span>
                    <input
                      aria-label="Shared folder to edit"
                      type="text"
                      placeholder="none — a folder in the workspace, like share"
                      value={shareDraft}
                      onChange={(event) => setShareDraft(event.target.value)}
                    />
                  </label>
                  <label className="vm__field">
                    <span>Installation image</span>
                    <input
                      aria-label="Installation image to edit"
                      type="text"
                      placeholder="none — the recipe's medium"
                      value={installerPathDraft}
                      onChange={(event) => setInstallerPathDraft(event.target.value)}
                    />
                  </label>
                  <label className="vm__field">
                    <span>Ports</span>
                    <textarea
                      aria-label="Ports to edit"
                      rows="2"
                      placeholder="none — 2222:22, 0.0.0.0:8080:80, 5353:53/udp"
                      value={portsDraft}
                      onChange={(event) => setPortsDraft(event.target.value)}
                    />
                  </label>
                  <button type="button" className="vm__create" onClick={() => saveEdits(selected)} disabled={busy}>
                    Save
                  </button>
                </div>
              )}
            </section>
          ) : null}

          {error ? <p className="modal__error" role="alert">{error}</p> : null}
        </div>

        {!maximized && mode === 'run' && !solo ? (
          <footer className="modal__footer">
            <button
              type="button"
              className="confirm__cancel"
              aria-label={running ? 'Stop the selected machine' : 'Start the selected machine'}
              onClick={() => (running ? stop(selected) : start(selected))}
              disabled={!selected || busy}
            >
              {running ? 'Stop' : 'Start'}
            </button>
            <button
              type="button"
              className="confirm__cancel"
              aria-label="Reset the selected machine"
              onClick={() => reset(selected)}
              disabled={!selected || busy}
            >
              Reset
            </button>
            <button
              type="button"
              className={`confirm__cancel${showDisks ? ' vm__disks--open' : ''}`}
              aria-pressed={showDisks}
              onClick={() => setShowDisks((value) => !value)}
              disabled={!selected}
            >
              Disks
            </button>
            <button
              type="button"
              className={`confirm__cancel${showShare ? ' vm__disks--open' : ''}`}
              aria-pressed={showShare}
              aria-label="Edit the machine"
              title={
                running
                  ? 'Stop the machine before changing its memory, CPUs or shared folder'
                  : 'Memory, CPUs and the host directory shared with the guest'
              }
              onClick={() => (showShare ? setShowShare(false) : openEdits(selected))}
              disabled={!selected}
            >
              Edit
              {selected?.share ? ` · share ${selected.share.split('/').filter(Boolean).pop()}` : ''}
            </button>
            <button
              type="button"
              className="confirm__cancel"
              aria-label={selected?.tpm ? 'Remove the TPM' : 'Give the machine a TPM'}
              title={
                running
                  ? 'Stop the machine before changing its TPM: it is part of how QEMU is started'
                  : 'A TPM 2.0, emulated by the host, for a guest that asks for one'
              }
              onClick={() => setTpm(selected)}
              disabled={!selected || busy || running || (!selected?.tpm && (!status?.tpm || !isX86Arch(selected?.arch)))}
            >
              TPM: {selected?.tpm ? '2.0' : 'none'}
            </button>
            <span className="vm__hint">{selected ? `${vmMedia(selected)} · ${selected.memory_mb} MB · ${selected.cpus} CPU` : 'No machine selected'}</span>
            <button
              type="button"
              className="confirm__cancel vm__delete"
              aria-label="Delete the selected machine"
              onClick={() => remove(selected)}
              disabled={!selected || busy}
            >
              Delete
            </button>
          </footer>
        ) : null}
      </div>
      {/* The recipe book, on top of the manager: writing one is not a different task, it is the same
          one a step earlier — and closing it reloads the picker the create form uses. */}
      {showRecipes ? (
        <VmRecipesModal
          client={client}
          sessionId={sessionId}
          onClose={() => setShowRecipes(false)}
          onChanged={() => {
            client?.loadVmRecipes?.(sessionId)
              ?.then?.((body) => { if (Array.isArray(body?.recipes)) setRecipes(body.recipes); })
              ?.catch?.(() => {});
          }}
        />
      ) : null}
      {dialog}
    </div>
  );
}
