// The workspace **settings** dialog: the one place an operator changes what a workspace is. It is a
// shell around three tabs — the workspace's own settings, the images it may run, and the environment
// its commands run with — plus the connection lines the container surfaces add.
//
// This file keeps what the tabs share: it loads the container surface (through
// `useWorkspaceContainerInfo`), holds each tab's draft so that switching tabs does not lose it,
// assembles the **patch** of what the operator changed, and owns the save/error state. The tabs are
// focused views beside it — `WorkspaceGeneralSettings`, `WorkspaceImageTable` and
// `WorkspaceEnvEditor` — with the connection lines in `WorkspaceConnectionDetails`.
//
// The backend is the authority on every switch: this dialog sends only what the operator changed, and
// shows the backend's own sentence when it refuses.

import { useEffect, useRef, useState } from 'react';
import ConfirmDialog from './ConfirmDialog.jsx';
import WorkspaceGeneralSettings from './WorkspaceGeneralSettings.jsx';
import WorkspaceImageTable from './WorkspaceImageTable.jsx';
import WorkspaceEnvEditor, { namedRows, envProblem } from './WorkspaceEnvEditor.jsx';
import { useWorkspaceContainerInfo } from './useWorkspaceContainerInfo.js';
import { fullAccessConfirmation } from './fullAccess.js';

// The resolution list is the Settings tab's own, but it is re-exported here because this is where the
// dialog's surface has always been.
export { RESOLUTION_OPTIONS } from './WorkspaceGeneralSettings.jsx';

/// The form's id, so the footer's Save button can sit **outside** the scrolling body and still submit
/// it (`<button form=…>`): the operator's *"the buttons to save and cancel are outside the scroll
/// region and fixed"*.
const FORM_ID = 'workspace-settings-form';

export default function WorkspaceSettingsModal({ workspace, client, onSubmit, onClose }) {
  // The general settings are one draft: the name, the desktop switch and its size, and the feature
  // switches, all edited together in the Settings tab. `workspace` is only read to seed it.
  const [settings, setSettings] = useState(() => ({
    name: workspace.name ?? '',
    // `null` from the API means "this workspace names no resolution": the default is what its screen
    // gets, so that is what the box shows.
    geometry: workspace.desktop_geometry || '1280x800',
    desktop: Boolean(workspace.desktop),
    gpu: Boolean(workspace.gpu),
    // The VM switch (`specs/qemu-vms-specs.md` §2.3): off unless the workspace already carries
    // `vm: true`, and sent only when the operator changed it.
    vm: Boolean(workspace.vm),
    // The container switches (`specs/feature-sandboxed-containers.md` §7.4), off unless the workspace
    // already carries them. `image_admin` is a **second** switch, offered only once containers are on:
    // running an allowed image and changing what every workspace can run are different powers.
    containers: Boolean(workspace.containers),
    imageAdmin: Boolean(workspace.image_admin),
    // The mode (`specs/full-access-specs.md` §1.1): one of two **words**, seeded from the record the
    // sidebar holds. Anything but `enabled` shows as Disabled, the fail-closed direction.
    fullAccess: workspace.full_access === 'enabled' ? 'enabled' : 'disabled',
  }));
  // Enabling it is the one write this dialog asks about before sending (`§5.4`): what the workspace's
  // sessions will be able to reach, and what stops when it goes on. Turning it **off** needs no
  // confirmation — it only removes access — so it is not routed through the dialog at all.
  const [confirming, setConfirming] = useState(null);
  // What the Images tab has selected: the catalogue's digests that are ticked, and the rules a
  // checkbox cannot express. The table edits it; it lives here because that tab unmounts when another
  // shows, and the patch below is assembled from it whichever tab Save is pressed on.
  const [imageSelection, setImageSelection] = useState(() => ({
    allowedDigests: new Set(
      (Array.isArray(workspace.allowed_images) ? workspace.allowed_images : [])
        .filter((image) => typeof image?.digest === 'string' && image.digest !== '')
        .map((image) => image.digest),
    ),
    otherRules: (Array.isArray(workspace.allowed_images) ? workspace.allowed_images : []).filter(
      (image) => typeof image?.rule === 'string' && !(typeof image.digest === 'string' && image.digest !== ''),
    ),
  }));
  // The environment editor's rows, for the same reason: the Environment tab unmounts, and the patch
  // below reads them. A row with an empty name is one the operator is still writing and is left out of
  // what is sent; an empty *value* is a value, and is sent as one.
  const [env, setEnv] = useState(() =>
    (Array.isArray(workspace.env) ? workspace.env : []).map((variable) => ({
      name: variable.name ?? '',
      value: variable.value ?? '',
    })),
  );
  // Whether the Environment tab shows the values or hides them. **On** by default: a workspace variable
  // is usually a credential, so the tab opens as if every value were a secret rather than showing them
  // until someone thinks to hide them. It is a view setting — not part of what Save writes, and not
  // persisted, so the next time the dialog opens the values are hidden again. It outlives the tab,
  // which unmounts as the operator switches, so it lives here rather than in the editor.
  const [maskValues, setMaskValues] = useState(true);
  // The catalogue, the admin port and the workspace's socket: the container surface, asked for once
  // when the dialog opens and handed to the tab that shows it.
  const { catalogue, catalogueError, admin, socket } = useWorkspaceContainerInfo(client, workspace.id);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const nameRef = useRef(null);
  // Which half of the dialog is showing: its settings, or the environment its commands run with.
  const [tab, setTab] = useState('settings');

  // The name is what an operator usually came to change: put the cursor there.
  useEffect(() => {
    nameRef.current?.focus();
    nameRef.current?.select?.();
  }, []);

  // Escape closes the dialog, like every other modal here.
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

  const submit = async (event) => {
    event?.preventDefault?.();
    const { name, fullAccess } = settings;
    const trimmed = name.trim();
    if (trimmed === '') {
      setError('The workspace needs a name.');
      return;
    }
    const problem = envProblem(env, tab === 'environment');
    if (problem) {
      setTab('environment');
      setError(problem);
      return;
    }
    // Enabling full access asks first, in the operator's own words (`§5.4`): the answer arrives through
    // the dialog rather than a browser `confirm()`, and cancelling changes nothing.
    if (fullAccess === 'enabled' && workspace.full_access !== 'enabled') {
      setConfirming({ ...fullAccessConfirmation(workspace), resolve: (answer) => { setConfirming(null); if (answer) send(); } });
      return;
    }
    send();
  };

  /// The write itself: only what the operator changed, so a field left alone is left alone by the
  /// backend (`PATCH` semantics), and the confirmation above has already been answered.
  const send = async () => {
    const { name, desktop, geometry, gpu, vm, containers, imageAdmin, fullAccess } = settings;
    const trimmed = name.trim();
    setBusy(true);
    setError('');
    // Only what changed: the backend leaves an omitted field exactly as it was. The desktop switch is
    // sent only when the operator moved it — a dialog save that echoed an unchanged `true` would be a
    // write the backend must refuse for a full-access workspace, and a control nobody touched is not a
    // change.
    const changes = { name: trimmed };
    if (desktop !== Boolean(workspace.desktop)) changes.desktop = desktop;
    // The mode: the word the combobox showed, and only when it moved.
    if (fullAccess !== (workspace.full_access === 'enabled' ? 'enabled' : 'disabled')) {
      changes.fullAccess = fullAccess;
    }
    const rows = namedRows(env);
    const stored = (Array.isArray(workspace.env) ? workspace.env : []).map((variable) => ({ name: variable.name, value: variable.value }));
    if (JSON.stringify(rows) !== JSON.stringify(stored)) changes.env = rows;
    if (geometry !== (workspace.desktop_geometry || '1280x800')) changes.geometry = geometry;
    if (gpu !== Boolean(workspace.gpu)) changes.gpu = gpu;
    if (vm !== Boolean(workspace.vm)) changes.vm = vm;
    if (containers !== Boolean(workspace.containers)) changes.containers = containers;
    // The image switches and the list are sent only while the feature is on: turning containers off
    // leaves the list stored, so turning them back on does not lose the operator's work.
    if (containers) {
      // `changes` is a **client**-shaped object, not the request body: `HarnessClient.configureWorkspace`
      // reads camelCase names (`allowedImages`, `imageAdmin`) and builds the wire body itself. This one
      // was written as `image_admin` when the second switch was added, so the switch was ticked, the
      // dialog sent everything but it, and the backend never heard about it — the operator's report
      // (*"i check it, save and when I open again it is unchecked"*). The test that catches it drives the
      // dialog through the real client and reads the PATCH body.
      if (imageAdmin !== Boolean(workspace.image_admin)) changes.imageAdmin = imageAdmin;
      // The table's answer: every checked image as a **digest** rule (immutable, and what "this image"
      // means), then the rules a checkbox cannot express — a tag or a repository wildcard the workspace
      // carried before, or one written through the API — kept as they were. Nothing is dropped by
      // saving the table, and nothing becomes allowed that the operator did not tick.
      const { allowedDigests, otherRules } = imageSelection;
      const rules = [
        ...[...allowedDigests].sort().map((digest) => ({ rule: digest, digest })),
        ...otherRules.map((image) => (image.digest ? { rule: image.rule, digest: image.digest } : { rule: image.rule })),
      ];
      const stored = (Array.isArray(workspace.allowed_images) ? workspace.allowed_images : []).map((image) =>
        image?.digest ? { rule: image.rule, digest: image.digest } : { rule: image?.rule },
      );
      if (JSON.stringify(rules) !== JSON.stringify(stored)) changes.allowedImages = rules;
    }
    const result = await onSubmit?.(changes)?.catch?.((err) => ({ status: 'error', error: String(err) }));
    setBusy(false);
    if (result && result.status === 'error') {
      setError(result.error || 'The workspace could not be saved.');
      return;
    }
    onClose?.();
  };

  return (
    <div className="modal-overlay" role="dialog" aria-modal="true" aria-label="Workspace settings">
      <div className="modal modal--workspace-settings">
        <header className="modal__header">
          <h2 className="modal__title">Workspace settings</h2>
          <button type="button" className="modal__close" onClick={onClose} aria-label="Close">×</button>
        </header>

        {/* Two tabs: what the workspace *is* (the three columns below), and the environment its
            commands run with. The strip is the dialog's own front door, so the environment table gets
            the room it needs instead of a fourth column squeezed beside the others. It sits **outside**
            the scrolling body, with the footer: tabs and buttons do not move when a long table is
            scrolled, and the dialog keeps one size whichever tab is showing. */}
        <div className="workspace-settings__tabs" role="tablist" aria-label="Workspace settings sections">
          {[
            { id: 'settings', label: 'Settings' },
            // The image table is its own tab because it is a list that scrolls: squeezed into a column
            // beside three switches it would be a box with two rows in it.
            { id: 'images', label: 'Images' },
            { id: 'environment', label: 'Environment' },
          ].map((entry) => (
            <button
              key={entry.id}
              type="button"
              role="tab"
              aria-selected={tab === entry.id}
              className={`workspace-settings__tab${tab === entry.id ? ' workspace-settings__tab--on' : ''}`}
              onClick={() => setTab(entry.id)}
              disabled={busy}
            >
              {entry.label}
            </button>
          ))}
        </div>

        {/* The **scroll region**: the tab's own content, and nothing else. It is the body of the
            dialog's own form, so Enter still submits from a field, while Save and Cancel live below it. */}
        <form id={FORM_ID} className="modal__body workspace-settings__form" onSubmit={submit}>
          {tab === 'settings' ? (
            <WorkspaceGeneralSettings
              settings={settings}
              setSettings={setSettings}
              socket={socket}
              busy={busy}
              nameRef={nameRef}
            />
          ) : null}

          {tab === 'images' ? (
            <WorkspaceImageTable
              catalogue={catalogue}
              catalogueError={catalogueError}
              admin={admin}
              containers={settings.containers}
              busy={busy}
              selection={imageSelection}
              onSelectionChange={setImageSelection}
            />
          ) : null}

          {tab === 'environment' ? (
            <WorkspaceEnvEditor
              env={env}
              onEnvChange={setEnv}
              busy={busy}
              maskValues={maskValues}
              onMaskValuesChange={setMaskValues}
            />
          ) : null}

          {error ? <p className="workspace-settings__error" role="alert">{error}</p> : null}
        </form>

        {/* The confirmation the operator answers before a workspace becomes unconfined: it is the
            app's one dialog (`ConfirmDialog.jsx`), so it looks like every other "are you sure?". */}
        {confirming ? (
          <ConfirmDialog
            open
            danger={confirming.danger}
            title={confirming.title}
            message={confirming.message}
            confirmLabel={confirming.confirmLabel}
            onConfirm={() => confirming.resolve(true)}
            onCancel={() => confirming.resolve(false)}
          />
        ) : null}

        <footer className="modal__footer">
          <button type="button" className="modal__cancel" onClick={onClose} disabled={busy}>Cancel</button>
          {/* Outside the form, so it names the form it submits (a submit button is not required to be a
              child of one): the buttons stay put while the region above them scrolls. */}
          <button type="submit" form={FORM_ID} className="modal__create" disabled={busy}>
            {busy ? 'Saving…' : 'Save'}
          </button>
        </footer>
      </div>
    </div>
  );
}
