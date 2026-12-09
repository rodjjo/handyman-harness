import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor, within } from '@testing-library/react';
import WorkspaceSettingsModal from '../src/WorkspaceSettingsModal.jsx';
import SessionsPanel from '../src/SessionsPanel.jsx';
import { HarnessClient } from '../src/client.js';

/**
 * The workspace settings dialog: rename, the desktop switch, and the desktop's resolution.
 *
 * The dialog sends what the operator changed to `PATCH /api/workspaces/{id}` and shows the backend's
 * own sentence when it refuses; the panel opens it from the workspace's menu.
 */

const WORKSPACE = {
  id: 'ws-1',
  name: 'plain',
  path: '/proj/plain',
  visibility: 'listing',
  created: '2026-09-19',
  desktop: false,
};

afterEach(cleanup);

function fakeClient(overrides = {}) {
  return {
    subscribe: () => () => {},
    getWorkspaces: () => [WORKSPACE],
    getSessions: () => [],
    getWorkspace: () => WORKSPACE,
    workspaceAdditions: () => [],
    configureWorkspace: vi.fn(async () => ({ status: 'ok', workspace_id: 'ws-1', name: 'plain', desktop: true, desktop_geometry: '1280x800' })),
    ...overrides,
  };
}

describe('WorkspaceSettingsModal', () => {
  it('offers the container switches, and the stored images as a table once containers are on', async () => {
    // The operator's own ask: "The allowed images for the workspace in our front-end should be a table
    // that list all the images that are already present and stored in our database of images, the only
    // thing the user need to do is to check/uncheck the image that is allowed in that workspace".
    const alpine = `sha256:${'ab'.repeat(32)}`;
    const app = `sha256:${'cd'.repeat(32)}`;
    const images = [
      { id: alpine, tags: ['alpine:3.20'], name: 'alpine:3.20', size: 1024, platform: 'linux/amd64' },
      { id: app, tags: [], name: 'ghcr.io/owner/app:v1', size: 2048, platform: 'linux/amd64' },
    ];
    const client = { getContainerImages: () => images, loadContainerImages: async () => images };
    const onSubmit = vi.fn().mockResolvedValue({ status: 'ok' });
    const workspace = { ...WORKSPACE, containers: false, image_admin: false, allowed_images: [] };
    render(<WorkspaceSettingsModal workspace={workspace} client={client} onSubmit={onSubmit} onClose={vi.fn()} />);

    // The image-administrator switch is not offered until containers are on; the Images tab is there
    // always, and says the feature is off rather than hiding the store.
    const containers = screen.getByRole('checkbox', { name: /containers/i });
    expect(containers.checked).toBe(false);
    expect(screen.queryByRole('checkbox', { name: /image administrator/i })).toBeNull();
    fireEvent.click(screen.getByRole('tab', { name: 'Images' }));
    expect(screen.getByText(/Containers are/)).toBeTruthy();

    // Back to Settings: the section is conditionally rendered, so the checkbox above is a detached node
    // by now and has to be found again (clicking a detached input changes nothing).
    fireEvent.click(screen.getByRole('tab', { name: 'Settings' }));
    fireEvent.click(screen.getByRole('checkbox', { name: /containers/i }));
    fireEvent.click(screen.getByRole('checkbox', { name: /image administrator/i }));
    fireEvent.click(screen.getByRole('tab', { name: 'Images' }));

    // The table lists **every stored image**, one row each plus the head, with a checkbox per row.
    const rows = screen.getAllByRole('row');
    expect(rows.length).toBe(images.length + 1);
    // The name and the tag list both read `alpine:3.20`, so the row is what is asserted, not one node.
    expect(screen.getAllByText('alpine:3.20').length).toBeGreaterThan(0);
    expect(screen.getAllByText('ghcr.io/owner/app:v1').length).toBeGreaterThan(0);
    expect(screen.getByText('0 of 2 allowed')).toBeTruthy();
    expect(screen.getByRole('checkbox', { name: 'Allow alpine:3.20' }).checked).toBe(false);

    // Ticking one is the whole gesture: it is allowed, and the count says so.
    fireEvent.click(screen.getByRole('checkbox', { name: 'Allow alpine:3.20' }));
    expect(screen.getByText('1 of 2 allowed')).toBeTruthy();
    fireEvent.click(screen.getByRole('checkbox', { name: 'Allow ghcr.io/owner/app:v1' }));
    expect(screen.getByText('2 of 2 allowed')).toBeTruthy();
    fireEvent.click(screen.getByRole('checkbox', { name: 'Allow ghcr.io/owner/app:v1' }));
    expect(screen.getByText('1 of 2 allowed')).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    const changes = onSubmit.mock.calls[0][0];
    expect(changes.containers).toBe(true);
    // The **client's** spelling, which the parent hands straight to `configureWorkspace`: the request
    // body's `image_admin` is built there, and a snake_case key here is a value the client never reads.
    expect(changes.imageAdmin).toBe(true);
    // A ticked image is allowed **by digest** — immutable, and what "this image" means.
    expect(changes.allowedImages).toEqual([{ rule: alpine, digest: alpine }]);
  });

  it('keeps a rule the table cannot express, and sends nothing when the ticks did not change', async () => {
    const digest = `sha256:${'ab'.repeat(32)}`;
    const images = [{ id: digest, tags: ['alpine:3.20'], name: 'alpine:3.20', size: 1, platform: 'linux/amd64' }];
    const client = { getContainerImages: () => images, loadContainerImages: async () => images };
    const onSubmit = vi.fn().mockResolvedValue({ status: 'ok' });
    const workspace = {
      ...WORKSPACE,
      containers: true,
      imageAdmin: false,
      allowed_images: [{ rule: digest, digest }, { rule: 'ghcr.io/owner/app/*' }],
    };
    render(<WorkspaceSettingsModal workspace={workspace} client={client} onSubmit={onSubmit} onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Images' }));

    // The stored image is ticked, and the wildcard — which a checkbox cannot express — is a row of its
    // own rather than something saving the table silently drops.
    expect(screen.getByRole('checkbox', { name: 'Allow alpine:3.20' }).checked).toBe(true);
    expect(screen.getByText('ghcr.io/owner/app/*')).toBeTruthy();

    // Nothing was touched, so nothing is sent: the backend leaves an omitted field alone.
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    expect(onSubmit.mock.calls[0][0].allowedImages).toBeUndefined();

    // Unticking the image removes it and keeps the wildcard.
    onSubmit.mockClear();
    fireEvent.click(screen.getByRole('checkbox', { name: 'Allow alpine:3.20' }));
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    expect(onSubmit.mock.calls[0][0].allowedImages).toEqual([{ rule: 'ghcr.io/owner/app/*' }]);
  });


  it('shows the workspace name and its desktop switch', () => {
    render(<WorkspaceSettingsModal workspace={WORKSPACE} onSubmit={vi.fn()} onClose={vi.fn()} />);
    expect(screen.getByLabelText('Name').value).toBe('plain');
    const desktop = screen.getByRole('checkbox', { name: /desktop/i });
    expect(desktop.checked).toBe(false) // a new workspace has none
  });

  it('lays the settings out in two columns, split by subject rather than by kind', () => {
    // The dialog was a tall single column whose own body scrolled and cropped the controls at the
    // bottom (`specs/virtual-machine-front-end.md` → *Workspace settings*), and then three columns
    // that were wildly uneven: the name alone in the first, the screen in the second, and the mode
    // plus four switches in the third (the operator's report: *"most of controls are at the 3rd column
    // and the first column has only the workspace name field"*). It is two now — the workspace itself,
    // and what it may use — so both halves carry real controls and every hint is written at half the
    // dialog's width.
    const { container } = render(<WorkspaceSettingsModal workspace={WORKSPACE} onSubmit={vi.fn()} onClose={vi.fn()} />);
    expect(container.querySelector('.modal--workspace-settings')).toBeTruthy();
    const columns = Array.from(container.querySelectorAll('.workspace-settings__grid > section'));
    expect(columns.map((column) => column.getAttribute('aria-label'))).toEqual(['Workspace', 'Features']);
    expect(columns).toHaveLength(2);

    // Each control is inside its own column, and the two are the subject split: what the workspace is
    // (its name, the mode that decides what its sandbox even is, its screen) against what it may use.
    const columnOf = (element) => columns.findIndex((column) => column.contains(element));
    for (const control of ['Name', 'Full access', 'Desktop resolution']) {
      expect(columnOf(screen.getByLabelText(control)), control).toBe(0);
    }
    for (const name of [/^gpu$/i, /^vms$/i, /^containers$/i]) {
      expect(columnOf(screen.getByRole('checkbox', { name })), String(name)).toBe(1);
    }
    expect(columnOf(screen.getByRole('checkbox', { name: /desktop/i }))).toBe(0);
  });

  it('carries each switch explanation as its own tooltip as well as under it', () => {
    // The operator's rule from the VM dialogs, applied here: the paragraph stays (a switch is a
    // decision, and the sentence beside it is what it means), and the same sentence rides on the
    // control so a reader scanning the switches does not have to read a column to find the one they
    // want. `title` cannot carry markup, so both halves are the one string in `WORKSPACE_HINTS`.
    render(<WorkspaceSettingsModal workspace={{ ...WORKSPACE, containers: true }} onSubmit={vi.fn()} onClose={vi.fn()} />);
    const tips = {
      'Name': /called in the session list/,
      'Full access': /no sandbox, no virtual screen/,
      'Desktop': /no session of this workspace starts a screen/,
      'Desktop resolution': /screens are created at/,
      'GPU': /CUDA, ROCm, OpenCL, Vulkan compute/,
      'VMs': /QEMU machines/,
      'Containers': /rootless containers/,
      'Image administrator': /shared store/,
    };
    for (const [label, pattern] of Object.entries(tips)) {
      const control = screen.getByLabelText(label);
      const owner = control.tagName === 'INPUT' && control.type === 'checkbox' ? control.closest('label') : control;
      expect(owner.getAttribute('title'), label).toMatch(pattern);
    }
    // …and the paragraph under each control is the **one-line** cue, not the detail again: that is what
    // makes the two columns fit without scrolling (measured: 729px of content before, 558px after).
    const lines = Array.from(document.querySelectorAll('.workspace-settings__hint')).map((node) => node.textContent);
    // name, full access, desktop, resolution, GPU, VMs, containers — and the image administrator,
    // which this render reveals by having `containers` on.
    expect(lines).toHaveLength(8);
    for (const line of lines) {
      expect(line.length, line).toBeLessThan(64);
      expect(line.endsWith('.'), line).toBe(true);
    }
    expect(lines).toContain('Hardware GPU access for its commands.');
  });

  it('offers the two resolutions, and says which one is the default', () => {
    // The combobox is the operator's whole interface to this setting: two sizes, with the one a
    // workspace that names none gets labelled as the default.
    render(<WorkspaceSettingsModal workspace={WORKSPACE} onSubmit={vi.fn()} onClose={vi.fn()} />);
    const box = screen.getByLabelText('Desktop resolution');
    expect(Array.from(box.options).map((option) => option.textContent)).toEqual([
      '1280x800 (default)',
      '1920x1080',
    ]);
    // A workspace that names none shows the default: that is what its screens get.
    expect(box.value).toBe('1280x800');
  });

  it('sends the resolution the operator picked, and only when it changed', async () => {
    const onSubmit = vi.fn(async () => ({ status: 'ok' }));
    render(<WorkspaceSettingsModal workspace={{ ...WORKSPACE, desktop: true }} onSubmit={onSubmit} onClose={vi.fn()} />);

    // Unchanged: the dialog does not send a field nobody touched.
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledWith({ name: 'plain' }));

    // Changed: it goes with the rest.
    fireEvent.change(screen.getByLabelText('Desktop resolution'), { target: { value: '1920x1080' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() =>
      expect(onSubmit).toHaveBeenLastCalledWith({ name: 'plain', geometry: '1920x1080' }),
    );
  });

  it('offers the GPU switch, off by default, and says what it does and does not buy', () => {
    // The switch is the operator's, per workspace, and off until they say otherwise — the same shape
    // as the desktop switch. The hint is part of the contract: a GPU workspace gets hardware compute
    // for its *commands*, while the session's screen stays software-rendered.
    render(<WorkspaceSettingsModal workspace={WORKSPACE} onSubmit={vi.fn()} onClose={vi.fn()} />);
    const gpu = screen.getByRole('checkbox', { name: /^GPU$/i });
    expect(gpu.checked).toBe(false);
    // The one-line cue is what the switch is *for*; the detail — what it buys and what it does not —
    // is the control's own `title` (the same sentence, plain text, because a tooltip carries no markup).
    expect(screen.getByText('Hardware GPU access for its commands.')).toBeTruthy();
    const detail = gpu.closest('label').getAttribute('title');
    expect(detail).toMatch(/CUDA, ROCm, OpenCL, Vulkan compute/);
    expect(detail).toMatch(/does not make the session's screen render with the GPU/i);
  });

  it('sends the GPU switch only when the operator changed it', async () => {
    const onSubmit = vi.fn(async () => ({ status: 'ok' }));
    render(<WorkspaceSettingsModal workspace={{ ...WORKSPACE, desktop: true }} onSubmit={onSubmit} onClose={vi.fn()} />);

    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledWith({ name: 'plain' }));

    fireEvent.click(screen.getByRole('checkbox', { name: /^GPU$/i }));
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() =>
      expect(onSubmit).toHaveBeenLastCalledWith({ name: 'plain', gpu: true }),
    );
  });

  it('shows a resolution set outside the dialog instead of an empty box', () => {
    // The API accepts any sane `WxH`, so a workspace set by hand must not render as "nothing
    // selected": it is the current value, marked as coming from elsewhere.
    render(
      <WorkspaceSettingsModal
        workspace={{ ...WORKSPACE, desktop: true, desktop_geometry: '1024x768' }}
        onSubmit={vi.fn()}
        onClose={vi.fn()}
      />,
    );
    const box = screen.getByLabelText('Desktop resolution');
    expect(box.value).toBe('1024x768');
    expect(Array.from(box.options).map((option) => option.textContent)).toContain(
      '1024x768 (set outside this dialog)',
    );
  });

  it('sends the name and the switch together', async () => {
    const onSubmit = vi.fn(async () => ({ status: 'ok' }));
    const onClose = vi.fn();
    render(<WorkspaceSettingsModal workspace={WORKSPACE} onSubmit={onSubmit} onClose={onClose} />);

    fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'renamed' } });
    fireEvent.click(screen.getByRole('checkbox', { name: /desktop/i }));
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledWith({ name: 'renamed', desktop: true }));
    await waitFor(() => expect(onClose).toHaveBeenCalled());
  });

  it('keeps the dialog open and shows the backend sentence when it refuses', async () => {
    const onSubmit = vi.fn(async () => ({ status: 'error', error: 'the workspace is in use' }));
    const onClose = vi.fn();
    render(<WorkspaceSettingsModal workspace={WORKSPACE} onSubmit={onSubmit} onClose={onClose} />);

    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    expect(await screen.findByRole('alert')).toHaveTextContent('the workspace is in use');
    expect(onClose).not.toHaveBeenCalled();
  });

  it('refuses an empty name without asking the backend', () => {
    const onSubmit = vi.fn();
    render(<WorkspaceSettingsModal workspace={WORKSPACE} onSubmit={onSubmit} onClose={vi.fn()} />);

    fireEvent.change(screen.getByLabelText('Name'), { target: { value: '   ' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    expect(screen.getByRole('alert')).toHaveTextContent('needs a name');
    expect(onSubmit).not.toHaveBeenCalled();
  });

  it('closes on Escape, like every other modal', () => {
    const onClose = vi.fn();
    render(<WorkspaceSettingsModal workspace={WORKSPACE} onSubmit={vi.fn()} onClose={onClose} />);
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(onClose).toHaveBeenCalled();
  });
});

describe('WorkspaceSettingsModal — the VM switch', () => {
  it('offers the VM switch, off by default, with the hint that says what it buys', () => {
    // The third switch, beside Desktop and GPU (`specs/qemu-vms-specs.md` §2.3). Off until the
    // operator says otherwise, and the hint names where the media comes from and what happens on a
    // first boot, because that is the whole model.
    render(<WorkspaceSettingsModal workspace={WORKSPACE} onSubmit={vi.fn()} onClose={vi.fn()} />);
    const vm = screen.getByRole('checkbox', { name: /^VMs$/i });
    expect(vm.checked).toBe(false);

    expect(screen.getByText('QEMU machines, from the Virtual machines tab.')).toBeTruthy();
    const detail = vm.closest('label').getAttribute('title');
    expect(detail).toMatch(/QEMU machines/);
    expect(detail).toMatch(/Installation images, ready-made\s+disks and BIOS\/UEFI firmware come from the harness database/);
    expect(detail).toMatch(/first boot from an installer installs\s+onto it/);
  });

  it('starts checked when the workspace already carries vm: true', () => {
    render(<WorkspaceSettingsModal workspace={{ ...WORKSPACE, vm: true }} onSubmit={vi.fn()} onClose={vi.fn()} />);
    expect(screen.getByRole('checkbox', { name: /^VMs$/i }).checked).toBe(true);
  });

  it('sends the VM switch only when the operator changed it', async () => {
    const onSubmit = vi.fn(async () => ({ status: 'ok', vm: true }));
    const onClose = vi.fn();
    render(<WorkspaceSettingsModal workspace={WORKSPACE} onSubmit={onSubmit} onClose={onClose} />);

    // Unchanged: the dialog does not send a field nobody touched — the desktop switch included, which
    // an untouched save used to echo back and which the backend must refuse while full access is on.
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledWith({ name: 'plain' }));
    // The submit is async: the footer reads "Saving…" (and disables the fields) until it settles.
    // Wait for the dialog to come back before the next edit — on a slower runner the state update
    // lands after the assertion above, and the second click would find no button named "Save".
    await waitFor(() => expect(screen.getByRole('button', { name: 'Save' })).toBeEnabled());

    // Changed: it goes with the rest, and the dialog closes on the backend's ok.
    fireEvent.click(screen.getByRole('checkbox', { name: /^VMs$/i }));
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(onSubmit).toHaveBeenLastCalledWith({ name: 'plain', vm: true }));
    await waitFor(() => expect(onClose).toHaveBeenCalled());
  });

  it('keeps the dialog open and shows the backend sentence when it refuses the VM switch', async () => {
    const onSubmit = vi.fn(async () => ({ status: 'error', error: 'this host has no QEMU binary' }));
    const onClose = vi.fn();
    render(<WorkspaceSettingsModal workspace={WORKSPACE} onSubmit={onSubmit} onClose={onClose} />);

    fireEvent.click(screen.getByRole('checkbox', { name: /^VMs$/i }));
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    expect(await screen.findByRole('alert')).toHaveTextContent('this host has no QEMU binary');
    expect(onClose).not.toHaveBeenCalled();
  });
});

describe('SessionsPanel — the workspace settings entry point', () => {
  it('opens the settings dialog from the workspace menu and saves through the client', async () => {
    const configureWorkspace = vi.fn(async () => ({ status: 'ok', name: 'renamed', desktop: true }));
    const client = fakeClient({ configureWorkspace });
    render(<SessionsPanel client={client} selectedSessionId={null} onSelect={vi.fn()} />);

    fireEvent.click(screen.getByRole('button', { name: /Workspace actions for plain/ }));
    // The **menu item**: the dialog has a tab called Settings too, and this is the one that opens it.
    fireEvent.click(screen.getByRole('menuitem', { name: 'Settings' }));

    const dialog = await screen.findByRole('dialog', { name: 'Workspace settings' });
    expect(dialog).toBeTruthy();
    fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'renamed' } });
    fireEvent.click(screen.getByRole('checkbox', { name: /desktop/i }));
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(configureWorkspace).toHaveBeenCalledWith('ws-1', { name: 'renamed', desktop: true }));
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Workspace settings' })).toBeNull());
  });
});

describe('WorkspaceSettingsModal — the Environment tab', () => {
  const WITH_ENV = {
    ...WORKSPACE,
    env: [
      { name: 'REGISTRY', value: 'registry.internal' },
      { name: 'PROXY', value: 'http://${HOST}:3128' },
    ],
  };

  it('offers its settings and its environment as two tabs, and shows what the workspace holds', () => {
    render(<WorkspaceSettingsModal workspace={WITH_ENV} onSubmit={vi.fn()} onClose={vi.fn()} />);
    const tabs = screen.getAllByRole('tab').map((tab) => tab.textContent);
    expect(tabs).toEqual(['Settings', 'Images', 'Environment']);
    expect(screen.getByRole('tab', { name: 'Settings' }).getAttribute('aria-selected')).toBe('true');
    // The settings half is the three columns it always was, and the table is not there yet.
    expect(screen.getByLabelText('Name')).toBeTruthy();
    expect(screen.queryByLabelText('Variable name 1')).toBeNull();

    fireEvent.click(screen.getByRole('tab', { name: 'Environment' }));
    expect(screen.getByRole('tab', { name: 'Environment' }).getAttribute('aria-selected')).toBe('true');
    expect(screen.queryByLabelText('Name')).toBeNull();
    expect(screen.getByLabelText('Variable name 1').value).toBe('REGISTRY');
    expect(screen.getByLabelText('Variable value 1').value).toBe('registry.internal');
    expect(screen.getByLabelText('Variable value 2').value).toBe('http://${HOST}:3128');
    // The one thing an operator cannot guess is the syntax: it is said in the pane, and on the field
    // itself as its tooltip (the dialog's own rule about explanations).
    expect(screen.getByText(/may name a variable of the harness's own environment/)).toBeTruthy();
    expect(screen.getByLabelText('Variable value 1').getAttribute('title')).toMatch(/\$\{NAME\}/);
  });

  it('hides every value until the toggle says otherwise, and the names stay readable', () => {
    // Asked for: *"add a toggle button, when activated it mask all the values like they all were
    // secrets. by default the toggle button is active when the dialog is open."* A workspace variable
    // is usually a credential, so the tab opens masked rather than showing them until someone thinks to
    // hide them — and it is a *view* switch: the names are not secrets, the values are, and hiding them
    // changes nothing about what Save writes.
    render(<WorkspaceSettingsModal workspace={WITH_ENV} onSubmit={vi.fn()} onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Environment' }));

    const mask = screen.getByRole('checkbox', { name: 'Hide values' });
    expect(mask.checked).toBe(true);
    // Masked as password fields (dots), which is what the browser hides everywhere, with autofill
    // kept away: a password input in a settings form is what a password manager offers to remember.
    for (const label of ['Variable value 1', 'Variable value 2']) {
      expect(screen.getByLabelText(label).type).toBe('password');
      expect(screen.getByLabelText(label).getAttribute('autocomplete')).toBe('new-password');
    }
    // The names are readable — they are what a person scans the table by.
    expect(screen.getByLabelText('Variable name 1').type).toBe('text');
    expect(screen.getByLabelText('Variable name 1').value).toBe('REGISTRY');
    // The value is still *there*, just not shown: revealing is a click, and nothing was lost.
    expect(screen.getByLabelText('Variable value 2').value).toBe('http://${HOST}:3128');

    fireEvent.click(mask);
    expect(mask.checked).toBe(false);
    expect(screen.getByLabelText('Variable value 1').type).toBe('text');
    expect(screen.getByLabelText('Variable value 2').type).toBe('text');
    // A variable added while revealed is revealed too, and the toggle still controls it.
    fireEvent.click(screen.getByRole('button', { name: 'Add variable' }));
    expect(screen.getByLabelText('Variable value 3').type).toBe('text');
    fireEvent.click(mask);
    expect(screen.getByLabelText('Variable value 3').type).toBe('password');
    // …and it is a view switch, not a value: the table still holds what it held.
    expect(screen.getByLabelText('Variable value 1').value).toBe('registry.internal');
  });

  it('adds, edits and removes variables, and saves the whole table', async () => {
    const onSubmit = vi.fn(async () => ({ status: 'ok' }));
    render(<WorkspaceSettingsModal workspace={WITH_ENV} onSubmit={onSubmit} onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Environment' }));

    fireEvent.change(screen.getByLabelText('Variable value 2'), { target: { value: 'http://${HOST}:8080' } });
    fireEvent.click(screen.getByRole('button', { name: 'Add variable' }));
    fireEvent.change(screen.getByLabelText('Variable name 3'), { target: { value: 'TOKEN' } });
    fireEvent.change(screen.getByLabelText('Variable value 3'), { target: { value: '${GITHUB_TOKEN}' } });
    fireEvent.click(screen.getByRole('button', { name: 'Remove variable 1' }));
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    const changes = onSubmit.mock.calls[0][0];
    expect(changes.env).toEqual([
      { name: 'PROXY', value: 'http://${HOST}:8080' },
      { name: 'TOKEN', value: '${GITHUB_TOKEN}' },
    ]);
    // The rest of the settings still travel with it (a field the operator did not touch keeps its value).
    expect(changes.name).toBe('plain');
    expect(changes.desktop).toBeUndefined();
  });

  it('takes a name the harness owns, a duplicate and a non-identifier as its own sentences', async () => {
    const onSubmit = vi.fn(async () => ({ status: 'ok' }));
    render(<WorkspaceSettingsModal workspace={WORKSPACE} onSubmit={onSubmit} onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Environment' }));
    fireEvent.click(screen.getByRole('button', { name: 'Add variable' }));

    // A name the sandbox decides for itself.
    fireEvent.change(screen.getByLabelText('Variable name 1'), { target: { value: 'DISPLAY' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await screen.findByRole('alert');
    expect(screen.getByRole('alert').textContent).toMatch(/the harness's own/);
    expect(onSubmit).not.toHaveBeenCalled();

    // …and a name set twice is two values for one variable.
    fireEvent.change(screen.getByLabelText('Variable name 1'), { target: { value: 'PATH' } });
    fireEvent.click(screen.getByRole('button', { name: 'Add variable' }));
    fireEvent.change(screen.getByLabelText('Variable name 2'), { target: { value: 'PATH' } });
    fireEvent.change(screen.getByLabelText('Variable value 2'), { target: { value: '/b' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(screen.getByRole('alert').textContent).toMatch(/set twice/));
    expect(onSubmit).not.toHaveBeenCalled();
  });

  it('clears the whole set when the last row is removed, and a blank row is not sent', async () => {
    const onSubmit = vi.fn(async () => ({ status: 'ok' }));
    render(<WorkspaceSettingsModal workspace={WITH_ENV} onSubmit={onSubmit} onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Environment' }));
    fireEvent.click(screen.getByRole('button', { name: 'Remove variable 1' }));
    fireEvent.click(screen.getByRole('button', { name: 'Remove variable 1' }));
    fireEvent.click(screen.getByRole('button', { name: 'Add variable' }));
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    expect(onSubmit.mock.calls[0][0].env).toEqual([]);
  });

  it('keeps one size whichever tab is showing, with the buttons outside the scroll region', () => {
    // Reported live: *"when I alternate tabs, the modal dialog is not suppose to resize, variables are
    // suppose to be scrollable inside a region while the buttons to save and cancel are outside the
    // scroll region and fixed."* The geometry itself is a browser's business (a layout probe measures
    // it); what a DOM test can hold is the shape that makes it true: the tab strip and the footer are
    // siblings of the scrolling body, not children of it, and both tabs live in one dialog.
    const { container } = render(<WorkspaceSettingsModal workspace={WITH_ENV} onSubmit={vi.fn()} onClose={vi.fn()} />);
    const dialog = container.querySelector('.modal--workspace-settings');
    const body = container.querySelector('.modal__body');
    const tabs = container.querySelector('.workspace-settings__tabs');
    const footer = container.querySelector('.modal__footer');
    for (const part of [tabs, body, footer]) {
      expect(part).toBeTruthy();
      expect(dialog.contains(part)).toBe(true);
    }
    // The pinned parts are outside the region that scrolls… (`closest` rather than `contains`: the
    // region is a `<form>`, and happy-dom's `contains` misreports a node inside one — the DOM's own
    // ancestry query is the honest one here.)
    expect(tabs.closest('.modal__body')).toBeNull();
    expect(footer.closest('.modal__body')).toBeNull();
    expect(screen.getByRole('button', { name: 'Save' }).closest('.modal__body')).toBeNull();
    expect(screen.getByRole('button', { name: 'Cancel' }).closest('.modal__body')).toBeNull();
    // …and the tab's content is inside it (the grid, or the table).
    expect(screen.getByLabelText('Name').closest('.modal__body')).toBe(body);

    // Switching tabs neither replaces the dialog nor its scroll region: the box keeps its size because
    // it is the same box.
    fireEvent.click(screen.getByRole('tab', { name: 'Environment' }));
    expect(container.querySelector('.modal--workspace-settings')).toBe(dialog);
    expect(container.querySelector('.modal__body')).toBe(body);
    expect(screen.getByLabelText('Variable name 1').closest('.modal__body')).toBe(body);
    expect(dialog.querySelector('.modal__footer')).toBe(footer);

    // The button outside the form still submits it by name.
    expect(screen.getByRole('button', { name: 'Save' }).getAttribute('form')).toBe('workspace-settings-form');
  });

  it('leaves the variables alone when the table was not touched', async () => {
    const onSubmit = vi.fn(async () => ({ status: 'ok' }));
    render(<WorkspaceSettingsModal workspace={WITH_ENV} onSubmit={onSubmit} onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    expect('env' in onSubmit.mock.calls[0][0]).toBe(false);
  });

  it('shows the line that connects a docker client to the deployment admin port', async () => {
    // specs/feature-sandboxed-containers.md §6.1: the operator pulls images through the admin port, so
    // the dialog hands them the exact `docker context create` line — with the deployment's real port and
    // paths — rather than describing it.
    const endpoint = {
      enabled: true,
      port: 2376,
      host: '127.0.0.1',
      ca: '/db/tls/ca.pem',
      cert: '/db/docker-admin/client.pem',
      key: '/db/docker-admin/client-key.pem',
      context_command:
        'docker context create harness --docker host=tcp://127.0.0.1:2376,ca=/db/tls/ca.pem,' +
        'cert=/db/docker-admin/client.pem,key=/db/docker-admin/client-key.pem',
    };
    const client = { getContainerAdmin: () => endpoint, loadContainerAdmin: async () => endpoint };
    const workspace = { ...WORKSPACE, containers: true, allowed_images: [] };
    render(<WorkspaceSettingsModal workspace={workspace} client={client} onSubmit={vi.fn()} onClose={vi.fn()} />);

    fireEvent.click(screen.getByRole('tab', { name: 'Images' }));
    await waitFor(() => expect(screen.getByText(/docker context create harness/)).toBeTruthy());
    const line = screen.getByText(/docker context create harness/);
    expect(line.textContent).toContain('tcp://127.0.0.1:2376');
    expect(line.textContent).toContain('/db/docker-admin/client.pem');
    expect(screen.getByText('/db/tls/ca.pem')).toBeTruthy();
  });

  it('carries every changed switch into the request body the client actually sends', async () => {
    // The dialog builds a **client-shaped** object and the panel hands it straight to
    // `HarnessClient.configureWorkspace`, which reads camelCase names (`allowedImages`, `imageAdmin`) and
    // builds the wire body itself. `imageAdmin` was written `image_admin` here, so ticking "Image
    // administrator" sent everything *but* that field and the backend never heard about it — the
    // operator's report: *"i check it, save and when I open again it is unchecked"*. The dialog's own
    // test could not see it (it asserts what `onSubmit` is handed), and the API's test could not either
    // (it PATCHes the wire shape directly), so this one drives the dialog through the **real client** and
    // reads the PATCH body: the two halves meet here or nowhere.
    const alpine = `sha256:${'ab'.repeat(32)}`;
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts = {}) => {
        calls.push({ url, opts });
        if (url.includes('/api/workspaces/ws-1') && opts.method === 'PATCH') {
          return {
            ok: true,
            json: async () => ({
              status: 'ok',
              workspace_id: 'ws-1',
              name: 'plain',
              desktop: true,
              containers: true,
              image_admin: true,
              allowed_images: [{ rule: alpine, digest: alpine }],
            }),
          };
        }
        if (url.includes('/api/container-admin')) return { ok: true, json: async () => ({ enabled: false }) };
        if (url.includes('/api/container-images')) return { ok: true, json: async () => ({ images: [{ id: alpine, name: 'alpine:3.20', tags: [], size: 1, platform: 'linux/amd64' }] }) };
        if (url.includes('/api/workspaces/ws-1/container-socket')) return { ok: true, json: async () => ({ enabled: false }) };
        return { ok: true, json: async () => ({}) };
      },
      WebSocketImpl: class { constructor() { this.readyState = 0; } send() {} close() {} },
    });
    const workspace = { ...WORKSPACE, containers: false, image_admin: false, allowed_images: [] };
    client._workspaces = [{ ...workspace }];

    render(
      <WorkspaceSettingsModal
        workspace={workspace}
        client={client}
        onSubmit={(changes) => client.configureWorkspace('ws-1', changes)}
        onClose={vi.fn()}
      />,
    );

    fireEvent.click(screen.getByRole('checkbox', { name: /containers/i }));
    fireEvent.click(await screen.findByRole('checkbox', { name: /image administrator/i }));
    fireEvent.click(screen.getByRole('tab', { name: 'Images' }));
    fireEvent.click(await screen.findByRole('checkbox', { name: 'Allow alpine:3.20' }));
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(calls.some((call) => call.opts?.method === 'PATCH')).toBe(true));
    const patch = calls.find((call) => call.opts?.method === 'PATCH');
    expect(JSON.parse(patch.opts.body)).toMatchObject({
      containers: true,
      // The wire spelling is the *client's* to choose: this is the assertion the bug would have failed.
      image_admin: true,
      allowed_images: [{ rule: alpine, digest: alpine }],
    });
  });

  it('says the admin surface is off when the deployment serves no admin port', async () => {
    // `--docker-port` is off by default, so the common case is a deployment with no admin port: the
    // dialog must say that, not print a context line that could not connect.
    const client = { getContainerAdmin: () => ({ enabled: false }), loadContainerAdmin: async () => ({ enabled: false }) };
    render(
      <WorkspaceSettingsModal
        workspace={{ ...WORKSPACE, containers: true, allowed_images: [] }}
        client={client}
        onSubmit={vi.fn()}
        onClose={vi.fn()}
      />,
    );
    fireEvent.click(screen.getByRole('tab', { name: 'Images' }));
    // (The sentence is split by the `<strong>` around it, so the assertion is on the text node the
    // dialog owns — and on the fact that no context line came with it.)
    await waitFor(() => expect(screen.getByText(/This deployment serves/)).toBeTruthy());
    expect(screen.getByText('no container admin port')).toBeTruthy();
    expect(screen.queryByText(/docker context create/)).toBeNull();
  });

  it('names the workspace socket and the DOCKER_HOST a sandboxed command uses', async () => {
    // The workspace side of §6.1: the containers hint says `DOCKER_HOST` works, and this is the line
    // that shows what it is and where the socket lives on the host.
    const socket = {
      status: 'ok',
      enabled: true,
      workspace: 'ws-1',
      socket: '/db/runtime/containers/ws-1/docker.sock',
      socket_inside: '/run/harness-containers.sock',
      docker_host: 'unix:///run/harness-containers.sock',
      served: true,
    };
    const client = { loadWorkspaceContainerSocket: async () => socket };
    render(
      <WorkspaceSettingsModal
        workspace={{ ...WORKSPACE, containers: true, allowed_images: [] }}
        client={client}
        onSubmit={vi.fn()}
        onClose={vi.fn()}
      />,
    );
    await waitFor(() => expect(screen.getByText('unix:///run/harness-containers.sock')).toBeTruthy());
    expect(screen.getByText('/db/runtime/containers/ws-1/docker.sock')).toBeTruthy();
  });

  it('shows no socket line while containers are off or the socket is not served', () => {
    // Nothing is bound for a workspace without the switch, so there is nothing to name: the block is
    // absent rather than empty.
    const client = { loadWorkspaceContainerSocket: async () => ({ enabled: false }) };
    render(
      <WorkspaceSettingsModal
        workspace={{ ...WORKSPACE, containers: false, allowed_images: [] }}
        client={client}
        onSubmit={vi.fn()}
        onClose={vi.fn()}
      />,
    );
    expect(screen.queryByText(/harness-containers\.sock/)).toBeNull();
  });
});

/**
 * The **full-access** switch (`specs/full-access-specs.md` §1.1, §5.1, §5.3, §5.4, §8): a combobox of
 * the two stored words, a confirmation before enabling, the sandbox switches rendered disabled — and
 * showing what they *mean* (off) rather than what is stored — and the sidebar chip that names the mode
 * in the workspace list.
 */
describe('WorkspaceSettingsModal — full access', () => {
  it('offers the mode as a combobox over the two stored words, Disabled by default', () => {
    render(<WorkspaceSettingsModal workspace={WORKSPACE} onSubmit={vi.fn()} onClose={vi.fn()} />);
    const box = screen.getByLabelText('Full access');
    expect(box.value).toBe('disabled');
    expect([...box.options].map((option) => option.value)).toEqual(['disabled', 'enabled']);
    expect([...box.options].map((option) => option.textContent)).toEqual(['Disabled', 'Enabled']);
    // The cue says what the mode is, and the combobox's own tooltip carries the whole sentence.
    expect(screen.getByText('Runs every command as you, on this machine.')).toBeTruthy();
    expect(box.getAttribute('title')).toMatch(/no sandbox, no virtual screen, no machines and no containers/);
  });

  it('asks before enabling, and sends only the word once the answer is yes', async () => {
    const onSubmit = vi.fn(async () => ({ status: 'ok' }));
    const onClose = vi.fn();
    render(<WorkspaceSettingsModal workspace={WORKSPACE} onSubmit={onSubmit} onClose={onClose} />);
    fireEvent.change(screen.getByLabelText('Full access'), { target: { value: 'enabled' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    // Nothing is written until the operator answers, and the prompt says what it will do.
    expect(onSubmit).not.toHaveBeenCalled();
    const prompt = await screen.findByRole('dialog', { name: "Give 'plain' full access?" });
    expect(within(prompt).getByText(/run commands as you, on this machine/)).toBeTruthy();
    expect(within(prompt).getByText(/that is running now will be stopped/)).toBeTruthy();

    // Cancelling writes nothing at all and leaves the dialog where it was.
    fireEvent.click(within(prompt).getByRole('button', { name: 'Cancel' }));
    await waitFor(() => expect(screen.queryByRole('dialog', { name: "Give 'plain' full access?" })).toBeNull());
    expect(onSubmit).not.toHaveBeenCalled();
    expect(screen.getByLabelText('Full access').value).toBe('enabled');

    // Answering yes sends the mode, and nothing else: the sandbox switches were not touched, and an
    // echoed `desktop: true` is exactly what the backend refuses while full access is on.
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Give full access' }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledWith({ name: 'plain', fullAccess: 'enabled' }));
    await waitFor(() => expect(onClose).toHaveBeenCalled());
  });

  it('turns the mode off without asking, sending only the word', async () => {
    const onSubmit = vi.fn(async () => ({ status: 'ok' }));
    render(<WorkspaceSettingsModal workspace={{ ...WORKSPACE, full_access: 'enabled' }} onSubmit={onSubmit} onClose={vi.fn()} />);
    fireEvent.change(screen.getByLabelText('Full access'), { target: { value: 'disabled' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledWith({ name: 'plain', fullAccess: 'disabled' }));
    expect(screen.queryByRole('dialog', { name: /full access\?$/ })).toBeNull();
  });

  it('renders the sandbox switches disabled and effective while the mode is on', () => {
    // Every switch stored on, so the dialog has something to supersede: the boxes read **off** (the
    // effective state the backend reports) and cannot be moved.
    const workspace = {
      ...WORKSPACE,
      full_access: 'enabled',
      desktop: true,
      gpu: true,
      vm: true,
      containers: true,
      image_admin: true,
    };
    render(<WorkspaceSettingsModal workspace={workspace} onSubmit={vi.fn()} onClose={vi.fn()} />);
    expect(screen.getByLabelText('Full access').value).toBe('enabled');
    for (const name of [/^Desktop$/, /^GPU$/, /^VMs$/, /^Containers$/, /image administrator/i]) {
      const box = screen.getByRole('checkbox', { name });
      expect(box.disabled).toBe(true);
      expect(box.checked).toBe(false);
    }
    expect(screen.getByLabelText('Desktop resolution').disabled).toBe(true);
    expect(screen.getByRole('status').textContent).toMatch(/the sandbox's own switches are superseded/);
  });

  it('marks a full-access workspace with a chip in the workspace list', () => {
    const dangerous = fakeClient({ getWorkspaces: () => [{ ...WORKSPACE, full_access: 'enabled' }] });
    render(<SessionsPanel client={dangerous} onSelect={vi.fn()} selectedId="" />);
    expect(screen.getByText('Full access')).toBeTruthy();
    cleanup();
    // …and a sandboxed workspace of the same shape carries nothing: the chip is the mode's, not the row's.
    render(<SessionsPanel client={fakeClient()} onSelect={vi.fn()} selectedId="" />);
    expect(screen.queryByText('Full access')).toBeNull();
  });
});
