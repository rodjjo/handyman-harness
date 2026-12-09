// The **full-access** mode, in the front end: the words, the confirmation, and the one place the
// effective switches are computed (`specs/full-access-specs.md`).
//
// A workspace with `full_access: enabled` runs its commands as the operator, with no sandbox at all —
// which means the surfaces that exist *because* of the sandbox are gone for it: the session screen, the
// machines, the containers and the image store. The backend is the authority on that (its
// `Workspace::*_enabled()` accessors supersede the stored switches), and the front end must not offer
// what cannot happen: a control whose every action is refused is worse than no control.
//
// This module is the front end's half of that rule, in one place:
//
//   * `DANGER_FULL_ACCESS_LABEL` — the exact words the operator asked for, replacing the conversation
//     header's Desktop button (`§5.2`). Pinned by a test: a label that drifts is a label nobody
//     recognizes.
//   * `fullAccessEnabled(workspace)` — the stored word, as `GET /api/workspaces` reports it.
//   * `workspaceSwitches(workspace)` — the **effective** switches, mirroring the backend's accessors,
//     so the notebook's tabs and the settings dialog read the same answer as the tool filter does.
//   * `fullAccessConfirmation(workspace)` — the prompt enabling asks for (`§5.4`).

/// The label that replaces the Desktop button in a full-access session's header. **Exactly** these
/// words: the operator asked for them, and `specs/full-access-specs.md` §5.2 pins them.
export const DANGER_FULL_ACCESS_LABEL = 'Danger - full access mode';

/// The one-line version, as the label's `title` and the settings hint (`§5.2`, `§6`).
export const FULL_ACCESS_HINT =
  'this workspace runs commands as you, on this machine: no sandbox, no virtual screen, no machines, no containers';

/// The two values of the field, in the order the combobox lists them: the default first, because the
/// default is what every workspace that does not name it shows.
export const FULL_ACCESS_OPTIONS = [
  { value: 'disabled', label: 'Disabled' },
  { value: 'enabled', label: 'Enabled' },
];

/// Whether a workspace (as the API reports it) runs as the operator.
///
/// Anything but the word `enabled` reads as sandboxed, which is the same fail-closed direction the
/// backend takes for a hand-edited file: a front end that guessed the other way would hide the
/// operator's controls on a typo.
export function fullAccessEnabled(workspace) {
  return workspace?.full_access === 'enabled';
}

/// The **effective** switches of a workspace, as the backend computes them
/// (`harness-database`'s `Workspace::*_enabled()`): full access supersedes the desktop, the GPU, the
/// machines, the containers and the image store, without erasing what the operator stored — so turning
/// it off gives their configuration back.
export function workspaceSwitches(workspace) {
  const danger = fullAccessEnabled(workspace);
  const stored = (value) => Boolean(value) && !danger;
  return {
    fullAccess: danger,
    desktop: stored(workspace?.desktop),
    gpu: stored(workspace?.gpu),
    vm: stored(workspace?.vm),
    containers: stored(workspace?.containers),
    imageAdmin: stored(workspace?.image_admin),
  };
}

/// The confirmation enabling asks for, in the operator's own words (`§5.4`): what the workspace's
/// sessions will be able to reach, and what is turned off — and stopped — by turning it on.
export function fullAccessConfirmation(workspace) {
  const name = workspace?.name || workspace?.id || 'this workspace';
  return {
    title: `Give '${name}' full access?`,
    message:
      'Its sessions will run commands as you, on this machine: your files, your keys, your network, ' +
      'your desktop. Machines, containers and the virtual screen are turned off for this workspace, ' +
      'and any of them that is running now will be stopped. Other workspaces\u2019 files and the ' +
      'harness\u2019s own database become readable to it.',
    confirmLabel: 'Give full access',
    danger: true,
  };
}
