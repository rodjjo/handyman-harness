// The **Settings** tab of the workspace dialog: rename the workspace, decide whether its sessions may
// have a desktop, pick the size that desktop is created at, and decide what its commands may use (the
// host's GPU, QEMU machines, rootless containers, full access).
// (Creating a workspace — the path picker — is `WorkspaceModal.jsx`.)
//
// It is a view over the dialog's settings draft: every field's value is the `settings` prop and every
// edit merges into it through `setSettings`, so the patch the operator saves is assembled in
// `WorkspaceSettingsModal.jsx`.
//
// **Two columns, by subject.** The tab used to be three columns, and the split was by *kind of thing*
// rather than by *how much of it there is*: the name sat alone in the first, the screen in the second,
// and everything an operator actually came to change — the mode and the four switches — in the third,
// which then ran far past the other two. Now the first column is the workspace **itself** (its name,
// the full-access mode, its screen) and the second is what it may **use** (the GPU, machines,
// containers and the image store), so the two halves are comparable and each hint is written at half
// the dialog's width instead of a third.
//
// Every control also carries its own explanation as a `title`: the paragraph under it stays, because a
// switch is a decision and the sentence beside it is what the decision means, and the tooltip is there
// for the reader who is scanning the switches rather than reading the column.
//
// Why the desktop switch exists. A desktop is not free: a session that has one runs an X server and a
// framebuffer for as long as it is up, and most workspaces do not need one. So a workspace is created
// with the desktop **off**, and this is where an operator turns it on (or takes it away again). The
// backend is the authority on what the switch does: a workspace with the desktop off starts no screen
// for any of its sessions, and its models are not offered the screen tools; its commands, files, jobs
// and network are exactly the same as any other workspace's.
//
// The **resolution** is a workspace attribute because a screen's size follows what the sessions in it
// do (a workspace of browser work wants the bigger screen; one that drives a small tool does not), and
// changing it must not resize anybody else's desktop. The list is the two sizes we put in front of an
// operator; a workspace set to anything else (the API accepts any sane `WxH`) shows its own value as
// the selected option rather than an empty box.
//
// The **GPU** switch is the same shape as the desktop one, and off for every new workspace: a device
// is something an operator grants on purpose (`specs/works-gpu-access-specs.md`). It is *not* the
// desktop switch's twin in what it buys, and the hint says so in the operator's words — a GPU
// workspace gets hardware compute for its commands (CUDA/ROCm/OpenCL/Vulkan), while an application on
// the session's **screen** stays software-rendered, because the harness's own X server has no GPU
// transport yet.

import { WorkspaceContainerSocket } from './WorkspaceConnectionDetails.jsx';
import { FULL_ACCESS_OPTIONS } from './fullAccess.js';

/// The sizes the combobox offers. `1280x800` is what a workspace that names none gets, and it is
/// labelled as the default because that is what choosing it means: the deployment's own default is
/// only ever seen by workspaces that never named a size.
export const RESOLUTION_OPTIONS = [
  { value: '1280x800', label: '1280x800 (default)' },
  { value: '1920x1080', label: '1920x1080' },
];

/// What each control means, written once, as **two** parts: the line the column shows, and the full
/// explanation that rides on the control as its `title`.
///
/// The dialog used to show the whole explanation under every control, and eight paragraphs of four to
/// six lines each were most of its height — measured in Chrome, 729px of content in a 558px body, so
/// the panel scrolled while two thirds of the dialog's width sat empty. A switch is a decision, so a
/// one-line cue stays in the open (what this switch is *for*), and the detail — what it does, what it
/// does not, what happens when it changes — is one hover away. The same rule the VM dialogs follow
/// (`docs/regression-coverage.md` → *the VM dialogs are forms that use their room*).
///
/// Plain text on purpose: a tooltip cannot carry markup, and a hint that means one thing on the control
/// and another under it is worse than a hint without a `<strong>`.
export const WORKSPACE_HINTS = {
  name: {
    line: 'Its name in the session list.',
    detail: 'What this workspace is called in the session list. Renaming it changes nothing else: its path, its sessions and its machines stay where they are.',
  },
  fullAccess: {
    line: 'Runs every command as you, on this machine.',
    detail: 'With full access on, the agent runs as you, on this machine: no sandbox, no virtual screen, no machines and no containers. Enabling it asks first.',
  },
  desktop: {
    line: 'A virtual screen for its sessions.',
    detail: 'With the desktop off, no session of this workspace starts a screen and the screen tools (screen_capture, pointer, mouse, keyboard) are not offered to the agent. Commands, files, jobs and the network are unchanged.',
  },
  resolution: {
    line: 'The size its screens are created at.',
    detail: "The size this workspace's screens are created at. A screen's size is fixed when it starts, so changing this stops the screens that are up: the next one comes back at the new size.",
  },
  gpu: {
    line: 'Hardware GPU access for its commands.',
    detail: "With the GPU on, this workspace's commands may use the host's graphics devices (CUDA, ROCm, OpenCL, Vulkan compute). It does not make the session's screen render with the GPU: applications on the screen stay software-rendered.",
  },
  vm: {
    line: 'QEMU machines, from the Virtual machines tab.',
    detail: "With VMs on, this workspace can run QEMU machines: start and stop them from the Virtual machines tab, and let the agent drive their consoles. Installation images, ready-made disks and BIOS/UEFI firmware come from the harness database; a machine's target disk is created inside this workspace, and a first boot from an installer installs onto it.",
  },
  containers: {
    line: 'Rootless containers, a docker command inside the sandbox.',
    detail: "With containers on, this workspace can run rootless containers: the agent gets the container tools, and a docker command inside the sandbox finds this workspace's own containers through DOCKER_HOST. Containers join the same network as the workspace's machines and commands, and they are gone when the harness restarts — a named volume is the only thing a container keeps.",
  },
  imageAdmin: {
    line: 'Pull, build and remove images in the shared store.',
    detail: "Off, this workspace may only run the images ticked in the Images tab. On, it may also pull, build and remove images in the harness's shared store — which is what every other workspace then has to choose from, so it is a separate decision.",
  },
};

export default function WorkspaceGeneralSettings({ settings, setSettings, socket, busy, nameRef }) {
  const { name, desktop, geometry, gpu, vm, containers, imageAdmin, fullAccess } = settings;
  const geometryOptions = RESOLUTION_OPTIONS.some((option) => option.value === geometry)
    ? RESOLUTION_OPTIONS
    : [...RESOLUTION_OPTIONS, { value: geometry, label: `${geometry} (set outside this dialog)` }];

  /// One field changed: the draft is the dialog's, so an edit merges into the field it names.
  const update = (field, value) => setSettings((current) => ({ ...current, [field]: value }));

  // While full access is on, the sandbox's own switches are **superseded**: they render disabled, and
  // they show the *effective* state (off) rather than the stored one — the backend is the authority,
  // and this is its answer (`specs/full-access-specs.md` §1.3, §5.1). The draft keeps the stored values
  // untouched, so turning full access back off in this dialog shows them again.
  const dangerous = fullAccess === 'enabled';
  const sandboxSwitch = (field, stored) => ({
    checked: dangerous ? false : stored,
    disabled: busy || dangerous,
    onChange: (event) => update(field, event.target.checked),
  });

  return (
    <div className="workspace-settings__grid">
      {/* The workspace **itself**: what it is called, whether it runs as the operator at all, and the
          screen its sessions get. */}
      <section className="workspace-settings__column" aria-label="Workspace">
        <div className="workspace-settings__group">
          <label className="workspace-settings__label" htmlFor="workspace-name">Name</label>
          <input
            id="workspace-name"
            ref={nameRef}
            className="workspace-settings__name"
            value={name}
            onChange={(event) => update('name', event.target.value)}
            disabled={busy}
            title={WORKSPACE_HINTS.name.detail}
          />
          <p className="workspace-settings__hint">{WORKSPACE_HINTS.name.line}</p>
        </div>

        {/* The **full-access** mode, above the switches it governs: with it on they are superseded, and
            the backend refuses a write that would turn one of them on
            (`specs/full-access-specs.md` §1.3, §5.1). A combobox rather than a checkbox because the
            field is a word with two values — and because a third could be added without redesigning the
            control. */}
        <div className="workspace-settings__group">
          <label className="workspace-settings__label" htmlFor="workspace-full-access">Full access</label>
          <select
            id="workspace-full-access"
            className={`workspace-settings__resolution${dangerous ? ' workspace-settings__full-access--on' : ''}`}
            value={fullAccess}
            onChange={(event) => update('fullAccess', event.target.value)}
            disabled={busy}
            title={WORKSPACE_HINTS.fullAccess.detail}
          >
            {FULL_ACCESS_OPTIONS.map((option) => (
              <option key={option.value} value={option.value}>{option.label}</option>
            ))}
          </select>
          <p className="workspace-settings__hint">{WORKSPACE_HINTS.fullAccess.line}</p>
          {dangerous ? (
            <p className="workspace-settings__full-access-note" role="status">
              Full access is <strong>on</strong>: the sandbox's own switches are superseded — the
              workspace runs as you, so there is no sandbox for a screen, a machine, a container or a GPU
              class to live in. They are kept as you set them, and come back when full access is turned
              off.
            </p>
          ) : null}
        </div>

        <div className="workspace-settings__group">
          <label className="workspace-settings__toggle" title={WORKSPACE_HINTS.desktop.detail}>
            <input type="checkbox" {...sandboxSwitch('desktop', desktop)} />
            <span>Desktop</span>
          </label>
          <p className="workspace-settings__hint">{WORKSPACE_HINTS.desktop.line}</p>

          <label className="workspace-settings__label" htmlFor="workspace-resolution">Desktop resolution</label>
          <select
            id="workspace-resolution"
            className="workspace-settings__resolution"
            value={geometry}
            onChange={(event) => update('geometry', event.target.value)}
            disabled={busy || dangerous || !desktop}
            title={WORKSPACE_HINTS.resolution.detail}
          >
            {geometryOptions.map((option) => (
              <option key={option.value} value={option.value}>{option.label}</option>
            ))}
          </select>
          <p className="workspace-settings__hint">{WORKSPACE_HINTS.resolution.line}</p>
        </div>
      </section>

      {/* What the workspace may **use**: the four switches the full-access mode supersedes, and the
          socket a sandboxed command reaches its containers by. */}
      <section className="workspace-settings__column" aria-label="Features">
        <div className="workspace-settings__group">
          <label className="workspace-settings__toggle" title={WORKSPACE_HINTS.gpu.detail}>
            <input type="checkbox" {...sandboxSwitch('gpu', gpu)} />
            <span>GPU</span>
          </label>
          <p className="workspace-settings__hint">{WORKSPACE_HINTS.gpu.line}</p>
        </div>

        <div className="workspace-settings__group">
          <label className="workspace-settings__toggle" title={WORKSPACE_HINTS.vm.detail}>
            <input type="checkbox" {...sandboxSwitch('vm', vm)} />
            <span>VMs</span>
          </label>
          <p className="workspace-settings__hint">{WORKSPACE_HINTS.vm.line}</p>
        </div>

        <div className="workspace-settings__group">
          <label className="workspace-settings__toggle" title={WORKSPACE_HINTS.containers.detail}>
            <input type="checkbox" {...sandboxSwitch('containers', containers)} />
            <span>Containers</span>
          </label>
          <p className="workspace-settings__hint">{WORKSPACE_HINTS.containers.line}</p>
          {containers ? (
            <>
              <label className="workspace-settings__toggle" title={WORKSPACE_HINTS.imageAdmin.detail}>
                <input type="checkbox" {...sandboxSwitch('imageAdmin', imageAdmin)} />
                <span>Image administrator</span>
              </label>
              <p className="workspace-settings__hint">{WORKSPACE_HINTS.imageAdmin.line}</p>
            </>
          ) : null}
          {containers && socket?.enabled ? (
            <WorkspaceContainerSocket socket={socket} />
          ) : null}
        </div>
      </section>
    </div>
  );
}
